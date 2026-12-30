//! The MCP servers a chat connects, brought in line with the config by `/reload`.

use super::*;

impl Chat {
    /// Brings the MCP servers in line with the config and returns the children row with the direct
    /// tools of every live server. A chat that started offline or without MCP has no servers to
    /// reload.
    pub(super) async fn reload_mcp(
        &self,
        setup: &Setup,
    ) -> Result<(SurfaceResult, Vec<Box<dyn AgentTool>>)> {
        if !self.overrides.mcp_enabled()
            || self.offline
            || self.lane.as_ref().is_some_and(|lane| lane.result_check)
        {
            return Ok((SurfaceResult::Unchanged, Vec::new()));
        }
        let mut loaded = frank_mcp::mcp::config::load(
            &setup.agent_dir,
            setup.project_config().as_deref(),
            &setup.plugin_mcp(&mut Vec::new())?,
            &setup.app.mcp,
        );
        crate::overrides::add_editor_mcp(&mut loaded, &self.overrides.mcp_servers, &setup.cwd);
        let settings = &setup.loaded.settings;
        let boxed = match super::chat_hooks::deny_policy(settings, &setup.cwd, &setup.agent_dir) {
            Ok(policy) => crate::write_scope::kernel_wrap(
                self.lane.is_some(),
                settings,
                &setup.global_only.settings,
                self.lane.as_ref().and_then(|lane| lane.seat.as_deref()),
                &setup.cwd,
                &policy.user_protected(),
                self.lane.as_ref().is_some_and(|lane| lane.result_check),
                crate::write_scope::lane_folder(
                    settings,
                    &setup.agent_dir,
                    &setup.cwd,
                    self.lane.as_ref().and_then(|lane| lane.lane_id.as_deref()),
                    self.lane.as_ref().and_then(|lane| lane.lane_folder.as_deref()),
                )
                .as_deref(),
            ),
            Err(error) => Some(Err(format!("{error:#}"))),
        };
        crate::python_tools::add_row(
            &mut loaded,
            &setup.agent_dir,
            boxed,
            settings,
            &setup.cwd,
            setup.trusted,
        );
        let seat_mcp = self.lane.as_ref().and_then(|lane| lane.mcp.clone());
        if let Some(names) = &seat_mcp {
            let missing = loaded.select_only(names);
            self.warnings.borrow_mut().extend(
                missing
                    .into_iter()
                    .map(|error| format!("frank: warning: {error}")),
            );
        } else if let Some(grants) = self
            .lane
            .as_ref()
            .and_then(|lane| lane.extension_tools.as_deref())
        {
            loaded.keep_reached(grants);
        }
        let exclude: &[String] = self.lane.as_ref().map_or(&[], |lane| lane.mcp_exclude.as_slice());
        loaded
            .servers
            .retain(|entry| !exclude.contains(&entry.name));
        self.warnings.borrow_mut().extend(
            loaded
                .errors
                .iter()
                .map(|error| format!("frank: warning: {error}")),
        );
        let (result, mut servers) = self
            .mcp
            .reload(
                &loaded,
                &setup.app.mcp,
                setup.loaded.settings.get::<McpSettings>(),
                &setup.children,
                &setup.cwd,
            )
            .await;
        let result = self.registry.reload(&loaded).await.onto(result);
        let failures = self.mcp.take_failures();
        self.warnings.borrow_mut().extend(
            failures
                .into_iter()
                .map(|failure| format!("frank: warning: {failure}")),
        );
        if let Some(names) = &seat_mcp {
            servers.retain(|server| names.contains(&server.name));
        }
        servers.retain(|server| !exclude.contains(&server.name));
        if matches!(result, SurfaceResult::Applied { .. }) {
            let names: Vec<String> = servers.iter().map(|server| server.name.clone()).collect();
            self.registry
                .emit_session_event(&self.root, EventName::McpServersChange, || {
                    SessionEvent::McpServersChange { servers: names }
                });
        }
        Ok((
            result,
            mcp_tool::direct_tools_of(&servers, &setup.app.mcp, &setup.spill_dir()),
        ))
    }
}
