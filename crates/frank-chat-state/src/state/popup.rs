use super::*;
use super::input::starts_command;

impl ChatState {
    /// Reopens completions for slash commands and file mentions at the cursor. A slash word that
    /// matches no command opens a one-row popup saying so. An `@` lookup starts on a worker
    /// thread and the popup opens when it answers.
    pub fn refresh_overlay(
        &mut self,
        input: &InputBuffer,
        provider: &dyn AutocompleteProvider,
        max_visible: usize,
        text_changed: bool,
        drawer: bool,
    ) {
        // A popup opened for the other buffer waits untouched for a non-text change, so it
        // survives a focus toggle and resumes on return. Typing in this buffer (`text_changed`)
        // instead drops it (cancelling a foreign scan so its answer cannot land) and falls
        // through to compute this buffer's own popup below.
        let foreign = match &self.overlay {
            Overlay::Complete { drawer: open, .. } | Overlay::Scanning { drawer: open, .. } => {
                *open != drawer
            }
            _ => false,
        };
        if foreign {
            if !text_changed {
                return;
            }
            self.cancel_scan();
            self.overlay = Overlay::Closed;
        }
        if let Overlay::Settings(picker) = &mut self.overlay {
            // The picker stays open; the first input line is its filter. Drawer typing is not
            // the filter, so it never refilters the picker's rows.
            if !drawer {
                picker.filter(&input.lines()[0]);
            }
            return;
        }
        if matches!(self.overlay, Overlay::Studio(_)) {
            return;
        }
        self.scan.cancel();
        self.overlay = Overlay::Closed;
        // A draft with no '@' and no command name cannot open a popup, so a plain-text key stops here.
        let (cursor_row, _) = input.cursor();
        let current = input.lines();
        let command = cursor_row == 0 && current[0].trim_start().starts_with('/');
        if !input.has_at() && !command {
            return;
        }
        if !current[cursor_row].contains('@') && !command {
            return;
        }
        let (row, col) = input.byte_cursor();
        if !current[row][..col].contains('@') && !command {
            return;
        }
        let lines = current.to_vec();
        let before = &lines[row][..col];
        if let Some(job) = provider.deferred_suggestions(&lines, row, col) {
            self.begin_scan(input, job, max_visible, drawer);
            return;
        }
        let options = SuggestionOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            force: false,
        };
        let found = provider
            .get_suggestions(&lines, row, col, &options)
            .or_else(|| self.no_command_match(before));
        self.show_completions(found, starts_command(input), max_visible, drawer);
    }

    /// The informing row for a slash word that names no command, when `before` ends in one.
    pub(super) fn no_command_match(&self, before: &str) -> Option<AutocompleteSuggestions> {
        let typed = before.trim_start();
        // A name with a `/` in it is a path (`/Volumes/name/a.png`), not a command: the submit path judges it so too.
        if !typed.starts_with('/')
            || typed.contains(' ')
            || frank_runtime::templates::judged_command_name(typed).is_none()
        {
            return None;
        }
        Some(AutocompleteSuggestions {
            items: vec![AutocompleteItem {
                value: String::new(),
                label: self.texts.select_empty_command.clone(),
                description: None,
                hint: None,
                directory: false,
            }],
            prefix: typed.to_owned(),
        })
    }

    /// Opens the completion popup for `found`; with nothing found it stays closed.
    pub(super) fn show_completions(
        &mut self,
        found: Option<AutocompleteSuggestions>,
        command_line: bool,
        max_visible: usize,
        drawer: bool,
    ) {
        let Some(found) = found else {
            return;
        };
        let hint = if !found.prefix.starts_with('@') && command_line
        {
            self.texts.select_hint_command.clone()
        } else {
            self.texts.select_hint_file.clone()
        };
        let query = found
            .prefix
            .trim_start_matches('@')
            .trim_start_matches('"')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let items = found
            .items
            .into_iter()
            .map(|item| SelectItem {
                value: item.value,
                label: item.label,
                description: item.description,
                hint: item.hint,
                directory: item.directory,
            })
            .collect::<Vec<SelectItem>>();
        let informing = items.iter().all(|item| item.value.is_empty());
        let mut list = SelectList::new(items, max_visible).with_query(query);
        if !informing {
            list = list.with_hint(hint);
        }
        list.select_best_match(&found.prefix);
        self.set_popup(Overlay::Complete {
            list,
            prefix: found.prefix,
            drawer,
        });
    }

    /// Tab with the popup closed. In a slash context with no space before the cursor it reopens
    /// the popup (pi `handleTabCompletion`, editor.ts:2266-2273). In an `@` context it reopens
    /// the file popup. Elsewhere it forces path completion as pi does, and a single match is
    /// spliced in at once.
    pub fn reopen_overlay(
        &mut self,
        input: &mut InputBuffer,
        provider: &dyn AutocompleteProvider,
        max_visible: usize,
        drawer: bool,
    ) {
        // Tab here forces a completion on this buffer; a popup opened for the other buffer is
        // left waiting instead of being spent on this one.
        let foreign = match &self.overlay {
            Overlay::Complete { drawer: open, .. } | Overlay::Scanning { drawer: open, .. } => {
                *open != drawer
            }
            _ => false,
        };
        if foreign {
            return;
        }
        let (row, col) = input.byte_cursor();
        let lines = input.lines().to_vec();
        let before = lines[row][..col].trim_start();
        if row == 0 && before.starts_with('/') {
            if !before.contains(' ') {
                self.refresh_overlay(input, provider, max_visible, false, drawer);
            }
            return;
        }
        if provider.deferred_suggestions(&lines, row, col).is_some() {
            self.refresh_overlay(input, provider, max_visible, false, drawer);
            return;
        }
        let options = SuggestionOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            force: true,
        };
        self.scan.cancel();
        self.overlay = Overlay::Closed;
        let found = provider.get_suggestions(&lines, row, col, &options);
        if !drawer && found.as_ref().is_none_or(|found| found.items.is_empty()) {
            // Main composer, nothing to complete: Tab inserts what a pasted tab inserts. The
            // sidechat drawer's draft keeps the Tab spent, as it was.
            input.insert_paste("\t");
            return;
        }
        let single = found.as_ref().is_some_and(|found| found.items.len() == 1);
        self.show_completions(found, starts_command(input), max_visible, drawer);
        if single {
            self.apply_overlay(input, provider);
        }
    }

    /// Brings the slash popup in step with the input after a key. A text change reopens it. A
    /// cursor move only re-queries a popup that is already open, so Escape keeps it closed until
    /// the next edit.
    pub fn sync_overlay(
        &mut self,
        input: &InputBuffer,
        provider: &dyn AutocompleteProvider,
        max_visible: usize,
        text_changed: bool,
        drawer: bool,
    ) {
        if text_changed || self.popup().is_some() {
            self.refresh_overlay(input, provider, max_visible, text_changed, drawer);
        }
    }

    /// Runs `f` on the buffer the popup works on: the drawer's draft when `drawer`, else the main
    /// input. The buffer is moved out for the call, so the overlay code takes it as an argument
    /// and never reads it through `self`.
    pub fn with_popup_input<R>(
        &mut self,
        drawer: bool,
        f: impl FnOnce(&mut Self, &mut InputBuffer) -> R,
    ) -> R {
        let slot = if drawer {
            &mut self.side.draft
        } else {
            &mut self.input
        };
        let mut buf = std::mem::replace(slot, InputBuffer::new());
        let out = f(self, &mut buf);
        let slot = if drawer {
            &mut self.side.draft
        } else {
            &mut self.input
        };
        *slot = buf;
        out
    }

    /// Completes the highlighted item into the input and closes the popup.
    pub fn apply_overlay(&mut self, input: &mut InputBuffer, provider: &dyn AutocompleteProvider) {
        let Overlay::Complete { list, prefix, .. } =
            std::mem::replace(&mut self.overlay, Overlay::Closed)
        else {
            return;
        };
        let Some(selected) = list.selected() else {
            return;
        };
        let item = AutocompleteItem {
            value: selected.value.clone(),
            label: selected.label.clone(),
            description: selected.description.clone(),
            hint: selected.hint.clone(),
            directory: selected.directory,
        };
        let (row, col) = input.byte_cursor();
        let done = provider.apply_completion(input.lines(), row, col, &item, &prefix);
        input.replace(done.lines, done.cursor_line, done.cursor_col);
    }
}
