# Privacy: what Frank sends and where

Frank sends no telemetry. No analytics or crash-reporting sender exists under `crates/`.

Frank sends data out only for a feature you invoke or configure:

- **Model providers.** Conversation messages, tool definitions and tool output go to the `baseUrl` of the catalog row or user model row that handles the turn (`crates/frank-ai/src/endpoint.rs`, `crates/frank-ai-anthropic/src/anthropic_messages.rs`).
- **Web search.** `web_search` is off by default: it runs only when `webSearch.model` names a catalog row (`crates/frank-settings/src/web.rs`). When it runs, the query goes to that row's provider, which receives the search request. With an ordered array of rows in `settings.toml`, a call can send the query to each provider tried in turn until one succeeds, so more than one provider may receive it; no provider is added by default.
- **Web fetch.** `webfetch` fetches the URLs a turn supplies (`crates/frank-tools-web/src/webfetch.rs`). It refuses loopback, link-local, private and cloud-metadata addresses unless `webfetch.allowPrivateHosts` is turned on.
- **Judge calls.** The judge endpoint, by default `https://ai-gateway.vercel.sh/v1/decisions`, receives the text a judge request scores: `frank judge`, the semantic ranking pass of the `find` tool, and the judge requests the runtime makes (`crates/frank-settings/src/judge.rs`, `crates/frank-tools-web/src/semantic.rs`, `crates/frank-runtime/src/judge.rs`).
- **Decision calls.** `frank decide` and the runtime's decision calls use the backend `decision.backend` names (`crates/frank-runtime/src/runtime/decision_backend.rs`, `crates/frank-decision/src/lib.rs`). The `model` backend sends each task to the catalog row `decision.model` names; the `decisions` backend sends choice tasks to that row provider's `/decisions` endpoint.
- **Channels.** The Discord and Telegram adapters contact their API hosts only when those channels are configured (`crates/frank-chan-discord/src/lib.rs`, `crates/frank-chan-telegram/src/lib.rs`).
- **Account upkeep.** Subscription usage polls read provider usage endpoints, and OAuth login and refresh contact the providers' OAuth endpoints (`crates/frank-settings/src/providers.rs`, `crates/frank-settings/src/panel.rs`).
- **Share.** `frank share` uploads a sealed session page only when you run it (`crates/frank-session/src/share.rs`).
- **Update.** `frank update` runs `git fetch` against the configured `update.remote` in `update.repo`; it contacts no update HTTP host (`crates/frank-update/src/update.rs`).

Local only:

- Browser automation talks to Chrome over the DevTools protocol on `127.0.0.1` (`crates/frank-browser`). Each agent process runs one headless Chrome with its profile in a `frank-browser-<pid>-<n>` folder under the system temp directory, which holds the cookies and logins of its tabs. The folder is removed when the last tab closes or the agent process ends (`crates/frank-browser/src/cdp.rs`, `WATCHDOG_SCRIPT`).
- Sessions, settings, OAuth login files, the judge and decision records, and the daemon's Unix socket live under the agent directory on this machine (`crates/frank-rpc/src/daemon/paths.rs`, `crates/frank-archive/src/session_archive.rs`).
- API keys are stored in the system keychain under names like `FRANK_<PROVIDER>_API_KEY` (`crates/frank-commands/src/provider_admin.rs`).
