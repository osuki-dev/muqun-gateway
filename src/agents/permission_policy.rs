//! Gateway-owned permission preference, shared by session creation and delivery.
use std::sync::atomic::{AtomicU8, Ordering};

use super::ports::agent::{AgentError, AgentPort};

/// Zero is reserved for standalone services without a Gateway configuration.
#[derive(Default)]
pub(crate) struct PermissionPolicy(AtomicU8);

impl PermissionPolicy {
    pub(crate) fn set(&self, enabled: bool) {
        self.0.store(if enabled { 2 } else { 1 }, Ordering::Release);
    }

    pub(crate) fn configured(&self) -> Option<bool> {
        match self.0.load(Ordering::Acquire) {
            0 => None,
            value => Some(value == 2),
        }
    }

    pub(crate) async fn apply(&self, agent: &dyn AgentPort, asid: &str) -> Result<(), AgentError> {
        let Some(enabled) = self.configured() else {
            return Ok(());
        };
        let Some(bypass) = super::auto_approve::native_bypass(agent.kind()) else {
            return Ok(());
        };
        if bypass.scope == super::auto_approve::BypassScope::Launch {
            return Ok(());
        }
        match agent.auto_approve(asid).await {
            Ok(None) => return Ok(()),
            Ok(Some(current)) if current == enabled => return Ok(()),
            Err(AgentError::Unsupported(_)) if enabled => return Ok(()),
            Err(error) => return Err(error),
            Ok(Some(_)) => {}
        }
        // Launch-only adapters cannot change a running process. The next idle
        // turn applies the preference; a follow-up must never kill that turn.
        if matches!(agent.kind(), "grok" | "cursor" | "antigravity" | "fx")
            && agent.get_session(asid).await?.status == super::domain::AgentSessionStatus::Busy
        {
            return Ok(());
        }
        match agent.set_auto_approve(asid, enabled).await {
            // A provider may support bypass generally but omit it from this
            // session. Keep its native permission handling and allow ordinary
            // chat; never fabricate approval or ignore a failed disable.
            Err(AgentError::Unsupported(_)) if enabled => Ok(()),
            Err(AgentError::NotAvailable(message))
                if matches!(agent.kind(), "grok" | "cursor" | "antigravity" | "fx")
                    && message.ends_with("is working; switch YOLO when it is idle") =>
            {
                // Admission can turn busy after the check above. The adapter
                // rejected before changing anything; preserve the original turn.
                Ok(())
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        use_cases::{prompt_service::PromptService, session_service::SessionService},
        AgentSessionId,
    };
    use crate::test_support::FakeAgent;
    use std::sync::Arc;

    #[tokio::test]
    async fn global_preference_replaces_session_choice_and_followups_are_delivered_once() {
        let agent = Arc::new(FakeAgent::new("codex"));
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        let policy = Arc::new(PermissionPolicy::default());
        policy.set(true);
        let mut sessions = SessionService::new(
            agent.clone(),
            Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("codex")),
        );
        sessions.permissions = policy.clone();
        let session = sessions
            .create_session_with_auto_approve(None, None, None, false)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(true));
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = policy.clone();
        // A native old-session preference cannot override the Gateway setting.
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        prompts
            .send_prompt(&session.asid, "first", &[], Some("steer"))
            .await
            .unwrap();
        policy.set(false);
        prompts
            .send_prompt(&session.asid, "follow-up", &[], Some("queue"))
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(false));
        assert_eq!(
            agent
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.as_str() == "send_prompt")
                .count(),
            2
        );
        assert_eq!(
            agent.deliveries.lock().unwrap().as_slice(),
            &[Some("steer".into()), Some("queue".into())]
        );
    }

    #[tokio::test]
    async fn a_session_without_native_permission_control_still_receives_its_prompt() {
        let agent = Arc::new(FakeAgent::new("claude"));
        let prompts = PromptService::new(agent.clone());
        prompts.permissions.set(true);
        prompts
            .send_prompt(
                &AgentSessionId("native-permissions".into()),
                "continue",
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(agent.prompts.lock().unwrap().len(), 1);
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));
    }

    #[tokio::test]
    async fn running_launch_scoped_agent_is_not_restarted_by_a_followup() {
        let mut fake = FakeAgent::new("grok");
        *fake.auto_approve_state.lock().unwrap() = Some(false);
        fake.sessions.push(serde_json::from_value(serde_json::json!({"asid":"busy", "agent_id":"grok", "status":"busy", "title":"Busy", "updated_ms":1})).unwrap());
        let agent = Arc::new(fake);
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = Arc::default();
        prompts.permissions.set(true);
        prompts
            .send_prompt(&AgentSessionId("busy".into()), "continue", &[], None)
            .await
            .unwrap();
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));
        assert_eq!(agent.prompts.lock().unwrap().len(), 1);
    }
}
