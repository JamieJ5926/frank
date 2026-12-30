//! The composer-driven `/add-provider` flow: name, then API base address, then a masked key.
//!
//! Ported from old Frank's `add_provider_prompt.rs` (earlier Frank), with its global state replaced
//! by one struct the chat owns. The key lives only in `AddProvider::key`, is passed to the keychain
//! write and cleared once the provider is stored. It never reaches the composer's own buffer, a
//! status string, the transcript, a session entry, or a model request.

use frank_runtime::runtime::setup::Setup;
use frank_commands::{accounts, login, provider_admin};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Name,
    Endpoint,
    Key,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The flow advanced and waits on the next step. The string is the composer's status line.
    Next(String),
    /// The provider is stored and the flow is over. The string is the result line.
    Stored(String),
}

#[derive(Debug)]
pub struct AddProvider {
    step: Step,
    name: String,
    endpoint: String,
    key: String,
    /// Set when `/login` started the flow: the stored line then names what the provider still needs.
    from_login: bool,
}

impl AddProvider {
    /// Starts the flow at the name step with empty buffers.
    pub fn begin() -> Self {
        Self {
            step: Step::Name,
            name: String::new(),
            endpoint: String::new(),
            key: String::new(),
            from_login: false,
        }
    }

    /// The flow `/login` starts for a row. The custom row (no provider) asks for the name, the base
    /// address and the key. An `apiKey` row names its provider and base address, so it asks for the key
    /// only; a row whose catalog names no base address asks for that address first.
    pub fn from_login(provider: Option<&str>, base_url: Option<&str>) -> Self {
        let step = match (provider, base_url) {
            (None, _) => Step::Name,
            (Some(_), None) => Step::Endpoint,
            (Some(_), Some(_)) => Step::Key,
        };
        Self {
            step,
            name: provider.unwrap_or_default().to_owned(),
            endpoint: base_url.unwrap_or_default().to_owned(),
            key: String::new(),
            from_login: true,
        }
    }

    /// The composer line for the current step. The key renders as one bullet per character, so the
    /// line's length still tells the typist what they typed.
    pub fn prompt_line(&self) -> String {
        match self.step {
            Step::Name => format!("add-provider name: {}", self.name),
            Step::Endpoint => format!("add-provider endpoint: {}", self.endpoint),
            Step::Key => format!(
                "add-provider key: {}",
                "\u{2022}".repeat(self.key.chars().count())
            ),
        }
    }

    fn buffer(&mut self) -> &mut String {
        match self.step {
            Step::Name => &mut self.name,
            Step::Endpoint => &mut self.endpoint,
            Step::Key => &mut self.key,
        }
    }

    pub fn push_char(&mut self, c: char) {
        self.buffer().push(c);
    }

    pub fn pop_char(&mut self) {
        self.buffer().pop();
    }

    /// Abandons the flow and drops every buffer, the key included.
    pub fn cancel(&mut self) {
        self.step = Step::Name;
        self.name.clear();
        self.endpoint.clear();
        self.key.clear();
    }

    /// Advances one step on Enter. The name and endpoint steps return a status naming the next
    /// step. The key step stores the provider and clears the flow on success; on failure every
    /// buffer is kept, so Enter retries the same key. None of the strings it returns carries the key.
    pub fn submit(&mut self) -> Result<Outcome, String> {
        match self.step {
            Step::Name => {
                if self.name.trim().is_empty() {
                    return Err("provider name is required".to_owned());
                }
                self.step = Step::Endpoint;
                Ok(Outcome::Next("add-provider: endpoint".to_owned()))
            }
            Step::Endpoint => {
                if self.endpoint.trim().is_empty() {
                    return Err("provider endpoint is required".to_owned());
                }
                self.step = Step::Key;
                Ok(Outcome::Next("add-provider: key (not logged)".to_owned()))
            }
            Step::Key => {
                if self.key.trim().is_empty() {
                    return Err("provider endpoint and key are required".to_owned());
                }
                self.store().map(Outcome::Stored)
            }
        }
    }

    fn store(&mut self) -> Result<String, String> {
        let setup = Setup::load(None).map_err(|error| format!("{error:#}"))?;
        // A sign-in started from `/login` replaces the key the provider already has; `/add-provider` refuses.
        let on_existing = if self.from_login {
            accounts::OnExisting::Replace
        } else {
            accounts::OnExisting::Refuse
        };
        let line = accounts::add(
            &setup,
            &self.name,
            Some(&self.endpoint),
            &self.key,
            on_existing,
            true,
        )
        .map_err(|error| format!("{error:#}"))?;
        let line = if self.from_login {
            let slug = provider_admin::provider_slug(&self.name);
            let next = login::next_step(&slug, None).unwrap_or_else(|error| format!("{error:#}"));
            format!("{line}; {next}")
        } else {
            line
        };
        self.step = Step::Name;
        self.name.clear();
        self.endpoint.clear();
        self.key.clear();
        Ok(line)
    }
}
