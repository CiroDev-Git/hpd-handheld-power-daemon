// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, instrument, warn};

use hpd_capabilities::backend::HwBackend;
use hpd_capabilities::power::PowerEnvelopeLimits;
use hpd_capabilities::profile::RuntimeConfig;
use hpd_error::HpdError;

use crate::effect::Effect;
use crate::inference::gpu_clock_range_for_tier;
use crate::reducer::reduce;
use crate::state::ProfileState;
use crate::transition::Transition;

/// Bound on the Transition mpsc channel. Sized for the bursty case of a
/// user spamming the CLI while AC + suspend events also enqueue
/// transitions; 32 has been more than enough in practice and gives
/// back-pressure long before any producer can OOM us.
pub const TRANSITION_CHANNEL_CAPACITY: usize = 32;

/// Main daemon orchestrator
pub struct Executor<B: HwBackend> {
    /// Shared so effect bodies can move onto the blocking pool.
    backend: Arc<B>,
    device_limits: PowerEnvelopeLimits,
    /// Publishes `device_limits` whenever a re-read changes them, so D-Bus
    /// readers (`get_hardware_limits`) never serve a boot-time snapshot.
    limits_tx: watch::Sender<PowerEnvelopeLimits>,
    /// Runtime-tunable knobs (cooling thresholds + SPPT/FPPT factors).
    /// Owned mutably by the executor and swapped on
    /// `Transition::ConfigReload` — passed to `reduce()` by reference on
    /// every iteration so the new values take effect immediately.
    config: RuntimeConfig,

    transition_rx: mpsc::Receiver<Transition>,

    state_tx: watch::Sender<ProfileState>,

    internal_tx: mpsc::Sender<Transition>,
    persister: crate::persistence::StatePersister,
}

impl<B: HwBackend + 'static> Executor<B> {
    /// Build a new executor and return it alongside a `watch::Receiver`
    /// observers can subscribe to (used by `hpd-dbus` to emit
    /// `PropertiesChanged`). `internal_tx` is a clone of the sender side
    /// of `transition_rx`; the executor uses it to enqueue
    /// `Transition::SyncPowerTarget` when a hardware write fails.
    pub fn new(
        backend: B,
        initial_state: ProfileState,
        device_limits: PowerEnvelopeLimits,
        config: RuntimeConfig,
        transition_rx: mpsc::Receiver<Transition>,
        internal_tx: mpsc::Sender<Transition>,
        persister: crate::persistence::StatePersister,
    ) -> (Self, watch::Receiver<ProfileState>) {
        let (state_tx, state_rx) = watch::channel(initial_state);
        let (limits_tx, _) = watch::channel(device_limits.clone());

        let executor = Self {
            backend: Arc::new(backend),
            device_limits,
            limits_tx,
            config,
            transition_rx,
            state_tx,
            internal_tx,
            persister,
        };

        (executor, state_rx)
    }

    /// Subscribe to the live hardware power limits. The value is updated
    /// whenever the executor re-reads the limits and finds them changed
    /// (boot/resume and AC/DC edges).
    pub fn limits_receiver(&self) -> watch::Receiver<PowerEnvelopeLimits> {
        self.limits_tx.subscribe()
    }

    /// Drains the transition channel until it closes, applying the
    /// reducer and dispatching the resulting effects in order. Exits
    /// cleanly once a `Transition::Shutdown` has been processed.
    pub async fn run(mut self) {
        info!("Executor started. Listening for transitions...");

        while let Some(transition) = self.transition_rx.recv().await {
            debug!(?transition, "Received transition");

            // ConfigReload mutates executor-owned runtime config, not
            // ProfileState. Intercept it before reduce() so the reducer
            // stays pure and the new values apply from the next iteration.
            if let Transition::ConfigReload(new_config) = transition {
                if new_config == self.config {
                    debug!("ConfigReload: no change");
                } else {
                    info!(
                        sppt_factor = new_config.sppt_factor,
                        fppt_factor = new_config.fppt_factor,
                        low_frac = new_config.profile_thresholds.low_frac,
                        high_frac = new_config.profile_thresholds.high_frac,
                        "ConfigReload applied"
                    );
                    self.config = new_config;
                }
                continue;
            }

            // Shutdown is processed through the reducer (which emits
            // PersistState), but we remember the variant so we can break
            // the loop *after* the resulting effects have been
            // dispatched — that guarantees state hits disk before exit.
            let is_shutdown = matches!(transition, Transition::Shutdown);

            let mut current_state = self.state_tx.borrow().clone();

            // On boot/resume, re-read the *real* AC state from hardware before
            // applying the policy. The in-memory `is_ac_connected` can be stale
            // across a suspend if the charger was (un)plugged while suspended
            // and the udev event was missed or arrives after `SystemResumed` —
            // without this, the daemon could (un)lock against the wrong power
            // source until the next live AC edge. Makes `SystemResumed`
            // authoritative regardless of the netlink monitor's timing.
            if matches!(transition, Transition::SystemResumed) {
                let ac = self
                    .read_blocking(|b| b.charge().map(|c| c.is_ac_connected()))
                    .await
                    .flatten();
                match ac {
                    Some(Ok(ac)) => current_state.is_ac_connected = ac,
                    Some(Err(e)) => {
                        warn!(error = %e, "Resume: could not re-read AC state; using last known")
                    }
                    None => {}
                }
            }

            // Hardware power limits can change under us: across a suspend
            // (BIOS/driver update, firmware that re-advertises its range)
            // and, on asus-armoury, on every AC/DC switch — the kernel
            // keeps *separate* AC and DC tables whose SPPT/FPPT minimums
            // differ (RC73XA: SPPT min 14 W on AC vs 13 W on DC). A stale
            // minimum is not cosmetic: it feeds the reducer's invariant
            // checks and `derive_boosted_envelope`, so it decides what
            // `max` resolves to and which user writes get clamped (a value
            // below the live table's minimum is rejected by the kernel).
            // Boot sends `SystemResumed` too, so this also keeps a
            // long-lived daemon honest without needing a restart.
            if matches!(
                transition,
                Transition::SystemResumed | Transition::AcPowerChanged(_)
            ) {
                self.refresh_device_limits().await;
            }

            match reduce(
                &current_state,
                transition,
                &self.device_limits,
                &self.config,
            ) {
                Ok(output) => {
                    // `ac_locked` is derived, not persisted: recompute it from
                    // the post-transition AC state + the (persisted, toggleable)
                    // `ac_max_performance` preference so the D-Bus `AcLocked`
                    // property always reflects reality. The reducer owns the
                    // *behaviour* of the lock; the executor owns this reported
                    // flag.
                    let mut new_state = output.new_state;
                    new_state.ac_locked = new_state.is_ac_connected && new_state.ac_max_performance;
                    if self.state_tx.send(new_state).is_err() {
                        error!("State observers dropped, stopping executor.");
                        break;
                    }

                    for effect in output.effects {
                        self.handle_effect(effect).await;
                    }
                    // Auto-cooling follow-up is the reducer's job:
                    // apply_power_target already infers and pushes the
                    // matching ApplyFanCurve effect when fan_follows_tdp is
                    // on. The platform profile is decoupled and never
                    // inferred. No post-reduce inference here.
                }
                Err(e) => {
                    error!(error = %e, "Reducer rejected transition due to invariant violation");
                }
            }

            if is_shutdown {
                info!("Shutdown processed, executor exiting");
                break;
            }
        }

        info!("Executor stopped.");
    }

    /// Re-read the hardware power limits and adopt them when they differ.
    /// Best-effort: on a read failure keep the cached limits rather than
    /// falling back to something invented.
    async fn refresh_device_limits(&mut self) {
        let Some(read) = self.read_blocking(|b| b.power().get_limits()).await else {
            return;
        };
        match read {
            Ok(limits) if limits != self.device_limits => {
                info!(
                    old_spl_max = self.device_limits.spl_max.0,
                    new_spl_max = limits.spl_max.0,
                    old_sppt_min = self.device_limits.sppt_min.0,
                    new_sppt_min = limits.sppt_min.0,
                    "Hardware power limits changed, adopting the new range"
                );
                self.limits_tx.send_replace(limits.clone());
                self.device_limits = limits;
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "Could not re-read power limits; using cached")
            }
        }
    }

    /// Dispatch a single effect to the backend. Every `Apply*` arm
    /// shares the same contract via [`Executor::rollback`]: on write
    /// failure, read the kernel-reported value back and re-inject the
    /// matching `Sync*` transition so the in-memory `ProfileState`
    /// stays consistent with hardware reality.
    ///
    /// `ApplyPlatformProfile` and `ApplyChargeThreshold` are no-ops
    /// when the underlying backend does not expose the matching
    /// capability ([`HwBackend::profile`] / [`HwBackend::charge`]
    /// returns `None`); the effect is logged at `debug` level and
    /// dropped. The reducer keeps emitting these effects regardless
    /// of capability presence — only the executor knows what the
    /// backend can do.
    ///
    /// The backend call (sysfs writes, EC settle sleeps, read-back) runs
    /// on tokio's blocking pool via `spawn_blocking` and is awaited before
    /// returning, so a slow or retrying write never stalls an async
    /// worker thread while effect ordering stays strictly sequential.
    #[instrument(skip(self), level = "debug")]
    async fn handle_effect(&self, effect: Effect) {
        if matches!(effect, Effect::PersistState) {
            let current_state = self.state_tx.borrow().clone();
            self.persister.save(&current_state).await;
            return;
        }

        let backend = Arc::clone(&self.backend);
        let fractions = self.config.gpu_clock_fractions;
        let joined = tokio::task::spawn_blocking(move || {
            apply_effect_blocking(&*backend, &fractions, effect)
        })
        .await;

        match joined {
            Ok(EffectOutcome::Done) => {}
            Ok(EffectOutcome::Failed { label, err, sync }) => {
                self.rollback(label, err, || sync).await;
            }
            Err(join_err) => {
                error!(error = %join_err, "Backend effect task did not complete");
            }
        }
    }

    /// Run a short backend read on the blocking pool. `None` means the
    /// blocking task itself failed (panic/cancel), already logged.
    async fn read_blocking<R, F>(&self, f: F) -> Option<R>
    where
        R: Send + 'static,
        F: FnOnce(&B) -> R + Send + 'static,
    {
        let backend = Arc::clone(&self.backend);
        match tokio::task::spawn_blocking(move || f(&backend)).await {
            Ok(v) => Some(v),
            Err(e) => {
                error!(error = %e, "Backend read task did not complete");
                None
            }
        }
    }

    /// Shared rollback path for every `Effect::Apply*` arm. On a backend
    /// write failure, attempt to read the current hardware state and
    /// re-inject the matching `Sync*` transition so `ProfileState`
    /// converges back to what the kernel actually reports.
    ///
    /// `build_sync_transition` is the per-effect adapter: it calls the
    /// matching `backend.get_*()` and wraps the value in the
    /// corresponding `Transition::Sync*` variant. Returning `Err` from
    /// it (hardware fully unreadable) leaves state diverged and logs a
    /// CRITICAL — by then we have no authoritative value to converge
    /// on, and refusing to drop pending effects is safer than guessing.
    ///
    /// Enqueues the `Sync*` transition with `try_send`, not `send().await`:
    /// this runs on the executor's own task, on the *same* bounded channel
    /// (`TRANSITION_CHANNEL_CAPACITY`) it drains, so an `.await` here would
    /// block the only consumer that could ever free up capacity — a full
    /// channel would deadlock the executor (and with it the whole daemon)
    /// forever. Dropping a rollback under saturation is safe: the next
    /// boot/resume re-assert reconciles state against hardware anyway.
    async fn rollback<F>(&self, effect_label: &'static str, err: HpdError, build_sync_transition: F)
    where
        F: FnOnce() -> Result<Transition, HpdError>,
    {
        error!(effect = effect_label, error = %err, "Backend write failed");
        match build_sync_transition() {
            Ok(transition) => {
                warn!(
                    effect = effect_label,
                    "Rolling back in-memory state to match hardware"
                );
                match self.internal_tx.try_send(transition) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => error!(
                        effect = effect_label,
                        "Rollback transition dropped: executor channel is full \
                         (state will reconcile on the next boot/resume re-assert)"
                    ),
                    Err(mpsc::error::TrySendError::Closed(_)) => error!(
                        effect = effect_label,
                        "Rollback transition could not be sent (executor channel closed)"
                    ),
                }
            }
            Err(read_err) => error!(
                effect = effect_label,
                error = %read_err,
                "CRITICAL: hardware state unreadable after write failure"
            ),
        }
    }
}

/// Result of running one effect's backend work on the blocking pool.
enum EffectOutcome {
    /// Applied, or intentionally skipped (capability absent).
    Done,
    /// The hardware write failed. `sync` is the already-read-back
    /// `Sync*` transition (read in the same blocking task, immediately
    /// after the failure) to feed [`Executor::rollback`].
    Failed {
        label: &'static str,
        err: HpdError,
        sync: Result<Transition, HpdError>,
    },
}

/// Synchronous body of [`Executor::handle_effect`] for every effect that
/// touches hardware. Runs on a blocking-pool thread.
fn apply_effect_blocking<B: HwBackend + ?Sized>(
    backend: &B,
    gpu_fractions: &hpd_capabilities::profile::GpuClockFractions,
    effect: Effect,
) -> EffectOutcome {
    fn failed(
        label: &'static str,
        err: HpdError,
        sync: Result<Transition, HpdError>,
    ) -> EffectOutcome {
        EffectOutcome::Failed { label, err, sync }
    }

    match effect {
        Effect::ApplyPowerEnvelope(target) => {
            let power = backend.power();
            if let Err(e) = power.set_target(&target) {
                return failed(
                    "ApplyPowerEnvelope",
                    e,
                    power.get_target().map(Transition::SyncPowerTarget),
                );
            }
            debug!("Power Envelope applied successfully");
        }
        Effect::ApplyPlatformProfile(new_profile) => {
            let Some(profile_cap) = backend.profile() else {
                debug!(
                    effect = "ApplyPlatformProfile",
                    "Backend does not expose PlatformProfile; ignoring"
                );
                return EffectOutcome::Done;
            };
            if let Err(e) = profile_cap.set_active_profile(&new_profile) {
                return failed(
                    "ApplyPlatformProfile",
                    e,
                    profile_cap
                        .get_active_profile()
                        .map(Transition::SyncPlatformProfile),
                );
            }
            debug!("Platform Profile applied successfully");
        }
        Effect::ApplyChargeThreshold(threshold) => {
            let Some(charge_cap) = backend.charge() else {
                debug!(
                    effect = "ApplyChargeThreshold",
                    "Backend does not expose ChargeControl; ignoring"
                );
                return EffectOutcome::Done;
            };
            if let Err(e) = charge_cap.set_end_threshold(threshold) {
                return failed(
                    "ApplyChargeThreshold",
                    e,
                    charge_cap
                        .get_end_threshold()
                        .map(Transition::SyncChargeThreshold),
                );
            }
            debug!("Charge threshold applied successfully");
        }
        Effect::ApplyFanCurve(selection) => {
            let Some(curve_cap) = backend.fan_curve() else {
                debug!(
                    effect = "ApplyFanCurve",
                    "Backend does not expose FanCurveControl; ignoring"
                );
                return EffectOutcome::Done;
            };
            // The backend reads the curve back and fails closed if the
            // EC rejected it. On failure, roll the in-memory level back
            // to what the EC actually runs (read live) so the reported
            // `fan_curve` never claims a preset the hardware refused.
            if let Err(e) = curve_cap.apply(&selection) {
                return failed(
                    "ApplyFanCurve",
                    e,
                    curve_cap.active_selection().map(Transition::SyncFanCurve),
                );
            }
            debug!("Fan curve applied successfully");
        }
        Effect::ResetFanCurve => {
            let Some(curve_cap) = backend.fan_curve() else {
                debug!(
                    effect = "ResetFanCurve",
                    "Backend does not expose FanCurveControl; ignoring"
                );
                return EffectOutcome::Done;
            };
            if let Err(e) = curve_cap.reset_to_auto() {
                return failed(
                    "ResetFanCurve",
                    e,
                    curve_cap.active_selection().map(Transition::SyncFanCurve),
                );
            }
            debug!("Fan curve reset to firmware auto");
        }
        Effect::ApplyGpuClockRange(tier) => {
            let Some(gpu_cap) = backend.gpu_clock() else {
                debug!(
                    effect = "ApplyGpuClockRange",
                    "Backend does not expose GpuClockRangeControl; ignoring"
                );
                return EffectOutcome::Done;
            };
            // Resolving a tier to a concrete range needs BOTH the
            // executor's `RuntimeConfig` (the curated fractions) AND a
            // live hardware read (`constraints()`) — the reducer has
            // the former but must never do the latter, and the L1
            // backend must never see the former. The executor is the
            // only layer holding both, so it alone can turn the
            // curated tier into a concrete `GpuClockRange`.
            let range = match gpu_cap.constraints() {
                Ok(constraints) => gpu_clock_range_for_tier(tier, &constraints, gpu_fractions),
                Err(e) => {
                    error!(
                        effect = "ApplyGpuClockRange",
                        error = %e,
                        "Could not read live GPU clock constraints; skipping"
                    );
                    return EffectOutcome::Done;
                }
            };
            if let Err(e) = gpu_cap.set_range(&range) {
                return failed(
                    "ApplyGpuClockRange",
                    e,
                    gpu_cap.active_range().map(Transition::SyncGpuClockRange),
                );
            }
            debug!("GPU clock range applied successfully");
        }
        Effect::ResetGpuClocks => {
            let Some(gpu_cap) = backend.gpu_clock() else {
                debug!(
                    effect = "ResetGpuClocks",
                    "Backend does not expose GpuClockRangeControl; ignoring"
                );
                return EffectOutcome::Done;
            };
            if let Err(e) = gpu_cap.reset_to_auto() {
                return failed(
                    "ResetGpuClocks",
                    e,
                    gpu_cap.active_range().map(Transition::SyncGpuClockRange),
                );
            }
            debug!("GPU clock reset to firmware auto");
        }
        // Handled on the async side (the persister is async).
        Effect::PersistState => {}
    }
    EffectOutcome::Done
}

#[cfg(test)]
mod tests {
    // Test code may use `.unwrap()` / `.expect()` / `panic!` freely; the
    // strict bar in `[workspace.lints.clippy]` applies to production code
    // only.
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use hpd_capabilities::power::PowerEnvelopeTarget;
    use hpd_capabilities::profile::ProfileName;
    use hpd_capabilities::testing::MockBackend;
    use hpd_capabilities::units::PowerMilliwatts;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn limits() -> PowerEnvelopeLimits {
        PowerEnvelopeLimits {
            spl_min: PowerMilliwatts(7_000),
            spl_max: PowerMilliwatts(35_000),
            sppt_min: PowerMilliwatts(7_000),
            sppt_max: PowerMilliwatts(43_000),
            fppt_min: PowerMilliwatts(7_000),
            fppt_max: PowerMilliwatts(55_000),
        }
    }

    fn sample_state() -> ProfileState {
        ProfileState {
            power_target: PowerEnvelopeTarget {
                spl: PowerMilliwatts(15_000),
                sppt: PowerMilliwatts(15_000),
                fppt: Some(PowerMilliwatts(15_000)),
            },
            active_profile: ProfileName::Balanced,
            is_ac_connected: false,
            charge_end_threshold: 80,
            fan_follows_tdp: true,
            last_dc_state: None,
            active_fan_curve: None,
            active_gpu_clock: None,
            gpu_follows_tdp: false,
            ac_max_performance: true,
            ac_locked: false,
        }
    }

    /// Regression for Audit §2.2 (2026-07): `rollback` used to `.await` a
    /// `send()` on the *same* bounded channel the executor's own `run()`
    /// loop drains. Had that channel ever been saturated when a rollback
    /// fired, the `.await` would never resolve — the only task that could
    /// free capacity is the one blocked on the send — deadlocking the
    /// executor, and with it the whole daemon, forever. `try_send` must
    /// return immediately instead, regardless of channel state.
    #[tokio::test]
    async fn rollback_does_not_block_when_channel_is_saturated() {
        let backend = MockBackend::new(sample_state().power_target.clone(), limits());

        let path = std::env::temp_dir().join(format!(
            "hpd_executor_rollback_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);

        // Capacity-1 channel, saturated by a transition nothing ever drains
        // (this test never spawns `run()`), so any `.await`-based send
        // would hang forever.
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Transition::Shutdown)
            .expect("first send into an empty capacity-1 channel must succeed");

        let (executor, _state_rx) = Executor::new(
            backend,
            sample_state(),
            limits(),
            RuntimeConfig::DEFAULT,
            rx,
            tx,
            persister,
        );

        let sync_target = PowerEnvelopeTarget {
            spl: PowerMilliwatts(10_000),
            sppt: PowerMilliwatts(11_500),
            fppt: Some(PowerMilliwatts(12_500)),
        };
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            executor.rollback("Test", HpdError::FeatureUnsupported, || {
                Ok(Transition::SyncPowerTarget(sync_target.clone()))
            }),
        )
        .await;

        assert!(
            result.is_ok(),
            "rollback must return promptly on a saturated channel, not hang"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// `device_limits` is read once at startup and cached for the process
    /// lifetime. `SystemResumed` (which boot also sends) must re-read it,
    /// or a firmware/driver update that changes the advertised range
    /// leaves the daemon clamping to a ceiling the hardware no longer
    /// has until someone restarts the service.
    ///
    /// Observed through behaviour rather than the private field: after
    /// the resume, `SetPreset(Max)` must resolve to the *new* `spl_max`.
    #[tokio::test]
    async fn resume_adopts_new_hardware_power_limits() {
        use hpd_capabilities::profile::TdpPreset;

        // Backend advertises a lower ceiling than the executor was built
        // with — the "firmware changed underneath us" case.
        let mut narrowed = limits();
        narrowed.spl_max = PowerMilliwatts(25_000);
        let backend = MockBackend::new(sample_state().power_target.clone(), narrowed);

        let path = std::env::temp_dir().join(format!(
            "hpd_executor_limits_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);

        let (tx, rx) = mpsc::channel(8);
        let (executor, state_rx) = Executor::new(
            backend,
            sample_state(),
            limits(), // stale 35 W ceiling
            RuntimeConfig::DEFAULT,
            rx,
            tx.clone(),
            persister,
        );

        let handle = tokio::spawn(executor.run());
        tx.send(Transition::SystemResumed).await.unwrap();
        tx.send(Transition::SetPreset(TdpPreset::Max))
            .await
            .unwrap();
        tx.send(Transition::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("executor must drain and exit")
            .expect("executor task must not panic");

        assert_eq!(
            state_rx.borrow().power_target.spl,
            PowerMilliwatts(25_000),
            "after resume, `max` must resolve to the hardware's re-read ceiling, not the stale one"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Regression: asus-armoury keeps separate AC and DC limit tables
    /// (RC73XA SPPT min: 14 W AC vs 13 W DC). The executor booted on DC
    /// and re-read limits only on `SystemResumed`, so after plugging in
    /// with the AC lock off (AC edge is a reducer no-op) a low-SPL write
    /// derived an SPPT from the stale DC minimum and the kernel rejected
    /// it. `AcPowerChanged` must re-read the limits too.
    #[tokio::test]
    async fn ac_edge_adopts_ac_table_limits_before_next_write() {
        let mut dc = limits();
        dc.sppt_min = PowerMilliwatts(13_000);
        let mut ac = limits();
        ac.sppt_min = PowerMilliwatts(14_000);

        let mut backend = MockBackend::new(sample_state().power_target.clone(), dc.clone());
        backend.ac_limits = Some(ac.clone());
        let handle_backend = backend.clone();

        let path = std::env::temp_dir().join(format!(
            "hpd_executor_ac_limits_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);

        let mut state = sample_state();
        state.ac_max_performance = false; // AC edge is a no-op, user stays in control
        let (tx, rx) = mpsc::channel(8);
        let (executor, _state_rx) = Executor::new(
            backend,
            state,
            dc, // booted on battery with the DC table
            RuntimeConfig::DEFAULT,
            rx,
            tx.clone(),
            persister,
        );

        let handle = tokio::spawn(executor.run());
        // The charger is plugged in: hardware now reports the AC table.
        handle_backend.ac_connected.store(true, Ordering::SeqCst);
        tx.send(Transition::AcPowerChanged(true)).await.unwrap();
        // Eco-class SPL: derived SPPT lands below the AC minimum unless
        // the AC table was adopted.
        tx.send(Transition::SetSpl(10)).await.unwrap();
        tx.send(Transition::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("executor must drain and exit")
            .expect("executor task must not panic");

        let writes: Vec<_> = handle_backend
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                hpd_capabilities::testing::RecordedCall::SetTarget(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(!writes.is_empty(), "the SetSpl must have reached hardware");
        for w in &writes {
            assert!(
                w.sppt.0 >= ac.sppt_min.0,
                "wrote SPPT {} mW below the AC minimum {} mW",
                w.sppt.0,
                ac.sppt_min.0
            );
        }

        let _ = std::fs::remove_file(&path);
    }

    /// The D-Bus layer reads limits from `limits_receiver()`; it must
    /// follow the executor's re-reads instead of freezing the boot value.
    #[tokio::test]
    async fn limits_receiver_follows_ac_table_changes() {
        let dc = limits();
        let mut ac = limits();
        ac.sppt_min = PowerMilliwatts(14_000);

        let mut backend = MockBackend::new(sample_state().power_target.clone(), dc.clone());
        backend.ac_limits = Some(ac.clone());
        let handle_backend = backend.clone();

        let path = std::env::temp_dir().join(format!(
            "hpd_executor_limits_rx_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);
        let (tx, rx) = mpsc::channel(8);
        let (executor, _state_rx) = Executor::new(
            backend,
            sample_state(),
            dc.clone(),
            RuntimeConfig::DEFAULT,
            rx,
            tx.clone(),
            persister,
        );
        let limits_rx = executor.limits_receiver();
        assert_eq!(*limits_rx.borrow(), dc);

        let handle = tokio::spawn(executor.run());
        handle_backend.ac_connected.store(true, Ordering::SeqCst);
        tx.send(Transition::AcPowerChanged(true)).await.unwrap();
        tx.send(Transition::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("executor must drain and exit")
            .expect("executor task must not panic");

        assert_eq!(*limits_rx.borrow(), ac);
        let _ = std::fs::remove_file(&path);
    }

    /// Backend whose power writes block the calling thread, like a slow
    /// sysfs write plus the EC settle-retry sleep in the ASUS backend.
    struct SlowBackend {
        inner: MockBackend,
        delay: Duration,
    }

    impl hpd_capabilities::power::PowerEnvelope for SlowBackend {
        fn get_limits(&self) -> Result<PowerEnvelopeLimits, HpdError> {
            self.inner.get_limits()
        }
        fn get_target(&self) -> Result<PowerEnvelopeTarget, HpdError> {
            self.inner.get_target()
        }
        fn set_target(&self, target: &PowerEnvelopeTarget) -> Result<(), HpdError> {
            std::thread::sleep(self.delay);
            self.inner.set_target(target)
        }
    }

    impl HwBackend for SlowBackend {
        fn power(&self) -> &dyn hpd_capabilities::power::PowerEnvelope {
            self
        }
        fn profile(&self) -> Option<&dyn hpd_capabilities::platform_profile::PlatformProfile> {
            self.inner.profile()
        }
    }

    /// Regression: effect bodies used to run inline on the async worker,
    /// so a slow/retrying sysfs write stalled every other task on that
    /// worker. With a single worker thread, a ticker task must keep
    /// running while the executor sits in a blocking backend write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn slow_backend_write_does_not_stall_the_runtime() {
        use std::sync::atomic::AtomicUsize;

        let mock = MockBackend::new(sample_state().power_target.clone(), limits());
        let backend = SlowBackend {
            inner: mock,
            delay: Duration::from_millis(300),
        };
        let path = std::env::temp_dir().join(format!(
            "hpd_executor_slow_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);
        let (tx, rx) = mpsc::channel(8);
        let (executor, _state_rx) = Executor::new(
            backend,
            sample_state(),
            limits(),
            RuntimeConfig::DEFAULT,
            rx,
            tx.clone(),
            persister,
        );

        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = {
            let ticks = Arc::clone(&ticks);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ticks.fetch_add(1, Ordering::SeqCst);
                }
            })
        };

        let handle = tokio::spawn(executor.run());
        tx.send(Transition::SetSpl(20)).await.unwrap();
        tx.send(Transition::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("executor must drain and exit")
            .expect("executor task must not panic");
        ticker.abort();

        // ~300 ms of blocking write at a 10 ms tick: a free worker ticks
        // many times; a blocked one ticks about once.
        assert!(
            ticks.load(Ordering::SeqCst) >= 10,
            "runtime stalled during the backend write ({} ticks)",
            ticks.load(Ordering::SeqCst)
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Moving backend calls to the blocking pool must not reorder
    /// effects: the profile write precedes the envelope re-assert that
    /// `SetProfile` emits after it (EC drops limits on a profile write).
    #[tokio::test]
    async fn effects_reach_hardware_in_emission_order() {
        use hpd_capabilities::testing::RecordedCall;

        let backend = MockBackend::new(sample_state().power_target.clone(), limits());
        let observer = backend.clone();
        let path = std::env::temp_dir().join(format!(
            "hpd_executor_order_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let persister = crate::persistence::StatePersister::new(&path);
        let (tx, rx) = mpsc::channel(8);
        let (executor, _state_rx) = Executor::new(
            backend,
            sample_state(),
            limits(),
            RuntimeConfig::DEFAULT,
            rx,
            tx.clone(),
            persister,
        );
        let handle = tokio::spawn(executor.run());
        tx.send(Transition::SetProfile(ProfileName::Performance))
            .await
            .unwrap();
        tx.send(Transition::SetSpl(12)).await.unwrap();
        tx.send(Transition::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("executor must drain and exit")
            .expect("executor task must not panic");

        let calls = observer.calls();
        assert!(
            matches!(
                calls.first(),
                Some(RecordedCall::SetProfile(ProfileName::Performance))
            ),
            "profile write must come first: {calls:?}"
        );
        assert!(
            matches!(calls.get(1), Some(RecordedCall::SetTarget(_))),
            "envelope re-assert must follow the profile write: {calls:?}"
        );
        match calls.last() {
            Some(RecordedCall::SetTarget(t)) => assert_eq!(t.spl, PowerMilliwatts(12_000)),
            other => panic!("the later SetSpl must be the last write, got {other:?}"),
        }
        let _ = std::fs::remove_file(&path);
    }
}
