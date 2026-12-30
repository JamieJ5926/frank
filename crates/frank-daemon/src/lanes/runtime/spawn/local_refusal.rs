use super::*;

impl LaneRuntime {
    /// The refusals that concern this machine alone: the disk floor, a resume a peer holds, and a provider
    /// out of credit. Their refusal is `refused`, so a revive that meets one waits for a later try.
    pub fn local_refusal(
        &self,
        resume: Option<&Path>,
        model: Option<&str>,
        carried: &[String],
        seat: &str,
        disk_floor_exempt: bool,
    ) -> Result<(), SpawnFailure> {
        if let Some((free, disk)) = self.short_disk(disk_floor_exempt) {
            return Err(SpawnFailure {
                code: None,
                message: format!(
                    "disk under the floor: {:.1} GiB free on {}, below gate.diskFloorGb = {}; no lane is admitted (frank doctor shows the same check)",
                    free as f64 / frank_loadbalance::disk::GIB as f64,
                    disk.dir.display(),
                    disk.floor_gb
                ),
                refused: true,
            });
        }
        self.refuse_remote_resume(resume)?;
        if let Some(provider) = self.refusing_provider(model, carried, seat)? {
            return Err(SpawnFailure {
                code: None,
                message: format!(
                    "provider {provider} is down: no lane is admitted on it until a probe answers"
                ),
                refused: true,
            });
        }
        Ok(())
    }

    /// The free bytes and the floor when the disk is under `gate.diskFloorGb`, told to the operator once.
    pub(super) fn short_disk(
        &self,
        disk_floor_exempt: bool,
    ) -> Option<(u64, frank_loadbalance::disk::DiskFloor)> {
        let disk = frank_loadbalance::disk::disk_floor(
            &self.workspace_root,
            self.cached_held_generation().settings().get::<GateSettings>().disk_floor_gb,
        );
        if disk.free_bytes.is_none() {
            eprintln!(
                "frank-daemon: disk floor: probe of {} failed, admitting anyway",
                disk.dir.display()
            );
        }
        if !disk.is_short() {
            self.disk_short.set(false);
            return None;
        }
        let free = disk.free_bytes.filter(|_| !disk_floor_exempt)?;
        if !self.disk_short.replace(true) {
            notify::send(
                &self.settings,
                &format!(
                    "frank-daemon: disk under the floor: {:.1} GiB free on {}, below gate.diskFloorGb = {}; new lanes wait",
                    free as f64 / frank_loadbalance::disk::GIB as f64,
                    disk.dir.display(),
                    disk.floor_gb
                ),
            );
        }
        Some((free, disk))
    }

    /// The down provider that would refuse a lane walking these models.
    pub(super) fn refusing_provider(
        &self,
        model: Option<&str>,
        carried: &[String],
        seat: &str,
    ) -> Result<Option<String>, SpawnFailure> {
        if self.outage.down().is_empty() {
            return Ok(None);
        }
        let chain = if carried.is_empty() {
            match model {
                Some(model) => vec![model.to_owned()],
                None => {
                    // The resolver's pick is the lane's first row; the seat's rows follow it.
                    let orch = self.orch.borrow();
                    let picked = orch.resolve_seat(seat).map_err(|error| error.to_string())?;
                    picked
                        .map(|resolved| resolved.model)
                        .into_iter()
                        .chain(orch.seat_rows(seat))
                        .collect()
                }
            }
        } else {
            // A placed lane walks the chain its placer resolved.
            carried.to_vec()
        };
        let Some(provider) = self.outage.spawn_refusal(&chain) else {
            return Ok(None);
        };
        // A switched-off provider is admitted: its lane's route names the switch (`frank provider on`),
        // and the off hold catches that lane. Refusing it here would say the provider is down until
        // the next probe, after `frank provider on` has already run.
        let off = self.switched_off().map_err(|error| SpawnFailure {
            code: None,
            message: format!("reading disabledProviders for the spawn failed: {error:#}"),
            refused: true,
        })?;
        Ok(Some(provider).filter(|provider| !off.contains(provider)))
    }
}
