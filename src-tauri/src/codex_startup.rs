use crate::codex_config_consistency::{CodexConfigConsistencyReport, CodexConfigConsistencyState};
use crate::store::AppState;
use std::future::Future;

#[derive(Clone, Debug, Eq, PartialEq)]
enum CodexStartupConfigState {
    Ready,
    Repairable,
    Blocked(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodexStartupLaunchOutcome {
    Disabled,
    AlreadyRunning,
    Launched,
}

trait CodexStartupOperations {
    fn launch_enabled(&self) -> bool;
    async fn codex_is_running(&mut self) -> Result<bool, String>;
    async fn inspect_config(&mut self) -> Result<CodexStartupConfigState, String>;
    async fn repair_config(&mut self) -> Result<(), String>;
    async fn launch_codex(&mut self) -> Result<bool, String>;
}

async fn execute_codex_startup_launch<O: CodexStartupOperations>(
    operations: &mut O,
    takeover_restore_ready: bool,
    app_ready: impl Future<Output = ()>,
) -> Result<CodexStartupLaunchOutcome, String> {
    if !operations.launch_enabled() {
        return Ok(CodexStartupLaunchOutcome::Disabled);
    }
    if !takeover_restore_ready {
        return Err("codex_startup_takeover_restore_not_ready".to_string());
    }
    // The main page may take time to load. Inspect the current process and
    // live config only after that wait, and honor any opt-out made meanwhile.
    app_ready.await;
    if !operations.launch_enabled() {
        return Ok(CodexStartupLaunchOutcome::Disabled);
    }
    if operations.codex_is_running().await? {
        return Ok(CodexStartupLaunchOutcome::AlreadyRunning);
    }

    let mut config_state = operations.inspect_config().await?;
    if config_state == CodexStartupConfigState::Repairable {
        operations.repair_config().await?;
        config_state = operations.inspect_config().await?;
    }
    if let CodexStartupConfigState::Blocked(reason) = config_state {
        return Err(format!("codex_startup_config_not_ready: {reason}"));
    }
    if config_state != CodexStartupConfigState::Ready {
        return Err("codex_startup_config_not_ready_after_repair".to_string());
    }

    if !operations.launch_enabled() {
        return Ok(CodexStartupLaunchOutcome::Disabled);
    }
    if operations.launch_codex().await? {
        Ok(CodexStartupLaunchOutcome::Launched)
    } else {
        Ok(CodexStartupLaunchOutcome::AlreadyRunning)
    }
}

fn config_state_from_report(report: &CodexConfigConsistencyReport) -> CodexStartupConfigState {
    match report.state {
        CodexConfigConsistencyState::Consistent => CodexStartupConfigState::Ready,
        CodexConfigConsistencyState::ExternalDrift => CodexStartupConfigState::Repairable,
        CodexConfigConsistencyState::Unavailable if report.provider_id.is_some() => {
            CodexStartupConfigState::Repairable
        }
        CodexConfigConsistencyState::NotApplicable
            if matches!(
                report.reason.as_deref(),
                Some("proxy_takeover_active" | "no_current_provider")
            ) =>
        {
            CodexStartupConfigState::Ready
        }
        _ => CodexStartupConfigState::Blocked(
            report
                .reason
                .clone()
                .unwrap_or_else(|| format!("config_state_{:?}", report.state)),
        ),
    }
}

struct SystemCodexStartupOperations<'a> {
    state: &'a AppState,
}

impl CodexStartupOperations for SystemCodexStartupOperations<'_> {
    fn launch_enabled(&self) -> bool {
        crate::settings::get_settings().launch_codex_desktop_with_ccswitch
    }

    async fn codex_is_running(&mut self) -> Result<bool, String> {
        let process = crate::codex_desktop::detect_running_codex_desktop().await?;
        Ok(process.is_some())
    }

    async fn inspect_config(&mut self) -> Result<CodexStartupConfigState, String> {
        crate::codex_config_consistency::repair_current_profile_provider_before_inspection(
            self.state,
        )
        .map_err(String::from)?;
        let report = crate::codex_config_consistency::inspect(self.state).map_err(String::from)?;
        Ok(config_state_from_report(&report))
    }

    async fn repair_config(&mut self) -> Result<(), String> {
        crate::codex_config_consistency::reproject_current_ccsm_config(self.state)
            .await
            .map(|_| ())
            .map_err(String::from)
    }

    async fn launch_codex(&mut self) -> Result<bool, String> {
        // Recheck process state after readiness without blocking an async worker.
        tokio::task::spawn_blocking(|| {
            crate::codex_desktop::launch_codex_desktop_with_ccswitch(true)
        })
        .await
        .map_err(|_| "Codex Desktop startup launch task failed".to_string())?
    }
}

pub(crate) async fn launch_after_startup_reconciliation(
    state: &AppState,
    takeover_restore_ready: bool,
    app_ready: impl Future<Output = ()>,
) -> Result<CodexStartupLaunchOutcome, String> {
    let mut operations = SystemCodexStartupOperations { state };
    execute_codex_startup_launch(&mut operations, takeover_restore_ready, app_ready).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    fn report(
        state: CodexConfigConsistencyState,
        provider_id: Option<&str>,
        reason: Option<&str>,
    ) -> CodexConfigConsistencyReport {
        CodexConfigConsistencyReport {
            state,
            provider_id: provider_id.map(str::to_string),
            expected_fingerprint: None,
            actual_fingerprint: None,
            changed_keys: Vec::new(),
            reason: reason.map(str::to_string),
            runtime_activation: crate::codex_config_consistency::CodexConfigRuntimeActivation {
                state:
                    crate::codex_config_consistency::CodexConfigRuntimeActivationState::NotRunning,
                app_server_started_at: None,
                config_modified_at: None,
                reason: None,
            },
        }
    }

    struct FakeStartupOperations {
        launch_enabled: Rc<Cell<bool>>,
        codex_running: Result<bool, String>,
        inspections: VecDeque<Result<CodexStartupConfigState, String>>,
        repair_result: Result<(), String>,
        launch_result: Result<bool, String>,
        events: Rc<RefCell<Vec<&'static str>>>,
    }

    impl CodexStartupOperations for FakeStartupOperations {
        fn launch_enabled(&self) -> bool {
            self.launch_enabled.get()
        }

        async fn codex_is_running(&mut self) -> Result<bool, String> {
            self.events.borrow_mut().push("detect_running");
            self.codex_running.clone()
        }

        async fn inspect_config(&mut self) -> Result<CodexStartupConfigState, String> {
            self.events.borrow_mut().push("inspect");
            self.inspections
                .pop_front()
                .expect("test must provide an inspection result")
        }

        async fn repair_config(&mut self) -> Result<(), String> {
            self.events.borrow_mut().push("repair");
            self.repair_result.clone()
        }

        async fn launch_codex(&mut self) -> Result<bool, String> {
            self.events.borrow_mut().push("launch");
            self.launch_result.clone()
        }
    }

    fn operations_with(
        inspections: impl IntoIterator<Item = CodexStartupConfigState>,
    ) -> FakeStartupOperations {
        FakeStartupOperations {
            launch_enabled: Rc::new(Cell::new(true)),
            codex_running: Ok(false),
            inspections: inspections.into_iter().map(Ok).collect(),
            repair_result: Ok(()),
            launch_result: Ok(true),
            events: Rc::default(),
        }
    }

    fn app_ready_must_not_be_polled() -> impl Future<Output = ()> {
        std::future::poll_fn(|_| panic!("startup should finish without waiting for app readiness"))
    }

    #[tokio::test]
    async fn repairs_and_rechecks_config_before_launching_codex() {
        let mut operations = operations_with([
            CodexStartupConfigState::Repairable,
            CodexStartupConfigState::Ready,
        ]);

        let outcome = execute_codex_startup_launch(&mut operations, true, std::future::ready(()))
            .await
            .expect("repairable config should be repaired before launch");

        assert_eq!(outcome, CodexStartupLaunchOutcome::Launched);
        assert_eq!(
            *operations.events.borrow(),
            ["detect_running", "inspect", "repair", "inspect", "launch"]
        );
    }

    #[tokio::test]
    async fn refuses_to_launch_when_repaired_config_is_still_not_ready() {
        let mut operations = operations_with([
            CodexStartupConfigState::Repairable,
            CodexStartupConfigState::Blocked("managed_projection_still_drifted".to_string()),
        ]);

        let error = execute_codex_startup_launch(&mut operations, true, std::future::ready(()))
            .await
            .expect_err("unverified config must block Codex launch");

        assert!(error.contains("managed_projection_still_drifted"));
        assert_eq!(
            *operations.events.borrow(),
            ["detect_running", "inspect", "repair", "inspect"]
        );
    }

    #[tokio::test]
    async fn refuses_to_launch_when_codex_takeover_restore_failed() {
        let mut operations = operations_with([CodexStartupConfigState::Ready]);

        let error =
            execute_codex_startup_launch(&mut operations, false, app_ready_must_not_be_polled())
                .await
                .expect_err("failed takeover restore must block Codex launch");

        assert!(error.contains("takeover_restore_not_ready"));
        assert!(operations.events.borrow().is_empty());
    }

    #[tokio::test]
    async fn already_running_codex_is_not_reconfigured_or_relaunched() {
        let mut operations = operations_with([CodexStartupConfigState::Repairable]);
        operations.codex_running = Ok(true);

        let outcome = execute_codex_startup_launch(&mut operations, true, std::future::ready(()))
            .await
            .expect("already-running Codex should be an idempotent no-op");

        assert_eq!(outcome, CodexStartupLaunchOutcome::AlreadyRunning);
        assert_eq!(*operations.events.borrow(), ["detect_running"]);
    }

    #[tokio::test]
    async fn failed_process_detection_blocks_startup_launch() {
        let mut operations = operations_with([CodexStartupConfigState::Ready]);
        let process_error = "Codex Desktop process identity could not be verified";
        operations.codex_running = Err(process_error.to_string());

        let error = execute_codex_startup_launch(&mut operations, true, std::future::ready(()))
            .await
            .expect_err("unknown process state must block Codex launch");

        assert_eq!(error, process_error);
        assert_eq!(*operations.events.borrow(), ["detect_running"]);
    }

    #[tokio::test]
    async fn disabled_startup_setting_does_not_touch_codex() {
        let mut operations = operations_with([CodexStartupConfigState::Ready]);

        operations.launch_enabled.set(false);
        let outcome =
            execute_codex_startup_launch(&mut operations, false, app_ready_must_not_be_polled())
                .await
                .expect("disabled startup is a successful no-op");

        assert_eq!(outcome, CodexStartupLaunchOutcome::Disabled);
        assert!(operations.events.borrow().is_empty());
    }

    #[tokio::test]
    async fn startup_waits_for_ccswitchmulti_before_inspecting_or_repairing_config() {
        let mut operations = operations_with([
            CodexStartupConfigState::Repairable,
            CodexStartupConfigState::Ready,
        ]);
        let events = Rc::clone(&operations.events);
        let app_ready = tokio::sync::Notify::new();
        let startup = execute_codex_startup_launch(&mut operations, true, app_ready.notified());
        tokio::pin!(startup);

        assert!(futures::poll!(startup.as_mut()).is_pending());
        assert!(events.borrow().is_empty());
        app_ready.notify_one();

        assert_eq!(startup.await.unwrap(), CodexStartupLaunchOutcome::Launched);
        assert_eq!(
            *events.borrow(),
            ["detect_running", "inspect", "repair", "inspect", "launch"]
        );
    }

    #[tokio::test]
    async fn turning_off_startup_launch_while_waiting_does_not_touch_codex() {
        let mut operations = operations_with([CodexStartupConfigState::Ready]);
        let launch_enabled = Rc::clone(&operations.launch_enabled);
        let events = Rc::clone(&operations.events);
        let app_ready = tokio::sync::Notify::new();
        let startup = execute_codex_startup_launch(&mut operations, true, app_ready.notified());
        tokio::pin!(startup);

        assert!(futures::poll!(startup.as_mut()).is_pending());
        launch_enabled.set(false);
        app_ready.notify_one();

        assert_eq!(startup.await.unwrap(), CodexStartupLaunchOutcome::Disabled);
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn consistent_and_active_takeover_reports_are_launch_ready() {
        assert_eq!(
            config_state_from_report(&report(
                CodexConfigConsistencyState::Consistent,
                Some("provider"),
                None,
            )),
            CodexStartupConfigState::Ready
        );
        assert_eq!(
            config_state_from_report(&report(
                CodexConfigConsistencyState::NotApplicable,
                Some("provider"),
                Some("proxy_takeover_active"),
            )),
            CodexStartupConfigState::Ready
        );
    }

    #[test]
    fn managed_drift_is_repairable_before_launch() {
        assert_eq!(
            config_state_from_report(&report(
                CodexConfigConsistencyState::ExternalDrift,
                Some("provider"),
                Some("live_config_changed"),
            )),
            CodexStartupConfigState::Repairable
        );
    }

    #[test]
    fn missing_current_provider_is_a_valid_unmanaged_startup() {
        assert_eq!(
            config_state_from_report(&report(
                CodexConfigConsistencyState::NotApplicable,
                None,
                Some("no_current_provider"),
            )),
            CodexStartupConfigState::Ready
        );
    }
}
