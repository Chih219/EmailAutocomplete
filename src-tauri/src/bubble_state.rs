use std::sync::{Arc, Mutex};

use crate::suffix_ranker::SuffixRanker;

#[derive(Debug, Clone)]
pub struct AdoptionRequest {
    pub session_id: u64,
    pub local: String,
    pub typed_domain: String,
    pub suffix: String,
    pub is_wechat: bool,
    pub target_hwnd: Option<isize>,
}

#[derive(Debug)]
pub enum TabKeyAction {
    PassThrough,
    InterceptOnly,
    StartAdoption(AdoptionRequest),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BubbleInputEvent {
    Character(char),
    Backspace,
    Invalid,
    NewAt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BubbleInputUpdate {
    Valid {
        session_id: u64,
        candidates: Vec<String>,
    },
    Invalid {
        session_id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCloseToken {
    pub session_id: u64,
    pub revision: u64,
}

#[derive(Debug)]
struct BubbleSession {
    id: u64,
    local: String,
    typed_domain: String,
    input_buffer: String,
    candidates: Vec<String>,
    selected_suffix: String,
    candidates_valid: bool,
    visible: bool,
    handling_adoption: bool,
    auto_close_revision: u64,
    is_wechat: bool,
    target_hwnd: Option<isize>,
}

struct BubbleInner {
    suffix_ranker: SuffixRanker,
    next_session_id: u64,
    session: Option<BubbleSession>,
}

#[derive(Clone)]
pub struct BubbleState {
    inner: Arc<Mutex<BubbleInner>>,
}

impl BubbleState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BubbleInner {
                suffix_ranker: SuffixRanker::new(),
                next_session_id: 0,
                session: None,
            })),
        }
    }

    pub fn match_suffixes(&self, typed_domain: &str) -> Vec<String> {
        self.inner
            .lock()
            .map(|inner| inner.suffix_ranker.match_suffixes(typed_domain))
            .unwrap_or_default()
    }

    pub fn record_tab_adoption(&self, suffix: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.suffix_ranker.record_tab_adoption(suffix);
        }
    }

    pub fn begin_session(
        &self,
        local: String,
        typed_domain: String,
        candidates: Vec<String>,
        is_wechat: bool,
        target_hwnd: Option<isize>,
    ) -> Option<u64> {
        let selected_suffix = candidates.first()?.clone();
        let mut inner = self.inner.lock().ok()?;
        inner.next_session_id = inner.next_session_id.wrapping_add(1);

        let session_id = inner.next_session_id;
        inner.session = Some(BubbleSession {
            id: session_id,
            local,
            typed_domain: typed_domain.clone(),
            input_buffer: typed_domain,
            candidates,
            selected_suffix,
            candidates_valid: true,
            visible: false,
            handling_adoption: false,
            auto_close_revision: 0,
            is_wechat,
            target_hwnd,
        });

        Some(session_id)
    }

    pub fn mark_visible(&self, session_id: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(session) = inner.session.as_mut().filter(|session| session.id == session_id) {
            session.visible = true;
        }
    }

    pub fn cancel_session(&self, session_id: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            inner.session = None;
        }
    }

    pub fn update_selected(&self, index: usize, suffix: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let Some(session) = inner.session.as_mut() else {
            return false;
        };
        if !session.visible || !session.candidates_valid {
            return false;
        }

        let candidate = session
            .candidates
            .get(index)
            .filter(|candidate| candidate.as_str() == suffix)
            .or_else(|| session.candidates.iter().find(|candidate| candidate.as_str() == suffix));
        let Some(candidate) = candidate else {
            return false;
        };
        session.selected_suffix = candidate.clone();
        true
    }

    pub fn on_tab_key_down(&self) -> TabKeyAction {
        let Ok(mut inner) = self.inner.lock() else {
            return TabKeyAction::PassThrough;
        };
        let Some(session) = inner.session.as_mut() else {
            return TabKeyAction::PassThrough;
        };
        if !session.visible {
            return TabKeyAction::PassThrough;
        }
        if !session.candidates_valid {
            return TabKeyAction::PassThrough;
        }
        if session.handling_adoption {
            return TabKeyAction::InterceptOnly;
        }

        session.handling_adoption = true;
        TabKeyAction::StartAdoption(adoption_request(session))
    }

    pub fn on_candidate_clicked(
        &self,
        index: usize,
        suffix: &str,
    ) -> Option<AdoptionRequest> {
        let mut inner = self.inner.lock().ok()?;
        let session = inner.session.as_mut()?;
        if !session.visible || !session.candidates_valid || session.handling_adoption {
            return None;
        }

        let candidate = session
            .candidates
            .get(index)
            .filter(|candidate| candidate.as_str() == suffix)?
            .clone();
        session.selected_suffix = candidate;
        session.handling_adoption = true;
        Some(adoption_request(session))
    }

    pub fn apply_input(&self, event: BubbleInputEvent) -> Option<BubbleInputUpdate> {
        let mut inner = self.inner.lock().ok()?;
        let session_id = {
            let session = inner.session.as_mut()?;
            if !session.visible || session.handling_adoption {
                return None;
            }

            match event {
                BubbleInputEvent::Character(character) => session.input_buffer.push(character),
                BubbleInputEvent::Backspace => {
                    session.input_buffer.pop();
                }
                BubbleInputEvent::Invalid => session.input_buffer.push('\u{FFFD}'),
                BubbleInputEvent::NewAt => return None,
            }
            session.id
        };

        let input_buffer = inner
            .session
            .as_ref()
            .filter(|session| session.id == session_id)?
            .input_buffer
            .clone();
        let candidates = if input_buffer.chars().all(is_domain_character) {
            inner.suffix_ranker.match_suffixes(&input_buffer)
        } else {
            Vec::new()
        };
        let session = inner
            .session
            .as_mut()
            .filter(|session| session.id == session_id)?;

        if candidates.is_empty() {
            session.candidates_valid = false;
            return Some(BubbleInputUpdate::Invalid { session_id });
        }

        session.typed_domain = input_buffer;
        session.selected_suffix = candidates.first()?.clone();
        session.candidates = candidates.clone();
        session.candidates_valid = true;
        Some(BubbleInputUpdate::Valid {
            session_id,
            candidates,
        })
    }

    pub fn mark_invalid_for_new_at(&self) -> Option<u64> {
        let mut inner = self.inner.lock().ok()?;
        let session = inner.session.as_mut()?;
        if !session.visible || session.handling_adoption {
            return None;
        }
        session.candidates_valid = false;
        Some(session.id)
    }

    pub fn active_candidates_valid(&self) -> Option<bool> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| {
                inner
                    .session
                    .as_ref()
                    .filter(|session| session.visible && !session.handling_adoption)
                    .map(|session| session.candidates_valid)
            })
    }

    pub fn bump_auto_close_revision(&self, session_id: Option<u64>) -> Option<AutoCloseToken> {
        let mut inner = self.inner.lock().ok()?;
        let session = inner.session.as_mut()?;
        if !session.visible || session.handling_adoption {
            return None;
        }
        if session_id.is_some_and(|expected| expected != session.id) {
            return None;
        }
        session.auto_close_revision = session.auto_close_revision.wrapping_add(1);
        Some(AutoCloseToken {
            session_id: session.id,
            revision: session.auto_close_revision,
        })
    }

    #[cfg(test)]
    pub fn is_auto_close_current(&self, token: AutoCloseToken) -> bool {
        self.inner
            .lock()
            .map(|inner| {
                inner.session.as_ref().is_some_and(|session| {
                    session.id == token.session_id
                        && session.auto_close_revision == token.revision
                        && session.visible
                        && !session.handling_adoption
                })
            })
            .unwrap_or(false)
    }

    pub fn claim_auto_close(&self, token: AutoCloseToken) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let Some(session) = inner.session.as_mut() else {
            return false;
        };
        if session.id != token.session_id
            || session.auto_close_revision != token.revision
            || !session.visible
            || session.handling_adoption
        {
            return false;
        }

        // Block input, wheel, Tab, and mouse activity before the main thread
        // hides the window. A concurrent reset either changes the revision
        // first or observes a closing session and becomes a no-op.
        session.visible = false;
        true
    }

    pub fn finish_session(&self, session_id: u64) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            inner.session = None;
            true
        } else {
            false
        }
    }

    pub fn is_current_session(&self, session_id: u64) -> bool {
        self.inner
            .lock()
            .map(|inner| {
                inner
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
            })
            .unwrap_or(false)
    }

    pub fn abort_tab_handling(&self, session_id: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(session) = inner.session.as_mut().filter(|session| session.id == session_id) {
            session.handling_adoption = false;
        }
    }
}

fn is_domain_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '-')
}

fn adoption_request(session: &BubbleSession) -> AdoptionRequest {
    AdoptionRequest {
        session_id: session.id,
        local: session.local.clone(),
        typed_domain: session.typed_domain.clone(),
        suffix: session.selected_suffix.clone(),
        is_wechat: session.is_wechat,
        target_hwnd: session.target_hwnd,
    }
}

impl Default for BubbleState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_lifecycle_tracks_visibility_selection_and_finish() {
        let state = BubbleState::new();
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::PassThrough
        ));

        let candidates = state.match_suffixes("g");
        let session = state
            .begin_session(
                "zhang".to_string(),
                "g".to_string(),
                candidates,
                true,
                Some(42),
            )
            .expect("session");
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::PassThrough
        ));

        state.mark_visible(session);
        assert!(state.update_selected(1, "@gmx.com"));
        let request = match state.on_tab_key_down() {
            TabKeyAction::StartAdoption(request) => request,
            other => panic!("expected StartAdoption, got {other:?}"),
        };
        assert_eq!(request.local, "zhang");
        assert_eq!(request.typed_domain, "g");
        assert_eq!(request.suffix, "@gmx.com");
        assert!(request.is_wechat);
        assert_eq!(request.target_hwnd, Some(42));
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::InterceptOnly
        ));

        state.record_tab_adoption(&request.suffix);
        assert_eq!(state.match_suffixes("g"), vec!["@gmx.com", "@gmail.com"]);
        assert!(state.finish_session(session));
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::PassThrough
        ));
    }

    #[test]
    fn candidate_click_uses_same_adoption_gate_as_tab() {
        let state = BubbleState::new();
        let candidates = state.match_suffixes("gm");
        let session = state
            .begin_session(
                "zhang".to_string(),
                "gm".to_string(),
                candidates.clone(),
                false,
                Some(7),
            )
            .expect("session");
        state.mark_visible(session);

        let click_request = state
            .on_candidate_clicked(1, "@gmx.com")
            .expect("click adoption request");
        assert_eq!(click_request.local, "zhang");
        assert_eq!(click_request.typed_domain, "gm");
        assert_eq!(click_request.suffix, "@gmx.com");
        assert_eq!(click_request.target_hwnd, Some(7));
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::InterceptOnly
        ));
        assert!(state.on_candidate_clicked(0, &candidates[0]).is_none());
    }

    #[test]
    fn input_updates_candidates_and_recovers_after_invalid_text() {
        let state = BubbleState::new();
        let session_id = state
            .begin_session(
                "zhang".to_string(),
                "g".to_string(),
                state.match_suffixes("g"),
                false,
                Some(11),
            )
            .expect("session");
        state.mark_visible(session_id);

        let valid = state
            .apply_input(BubbleInputEvent::Character('m'))
            .expect("valid input update");
        let candidates = match valid {
            BubbleInputUpdate::Valid {
                session_id: update_session,
                candidates,
            } => {
                assert_eq!(update_session, session_id);
                candidates
            }
            other => panic!("expected valid update, got {other:?}"),
        };
        assert_eq!(candidates, vec!["@gmail.com", "@gmx.com"]);

        assert!(matches!(
            state.apply_input(BubbleInputEvent::Character('z')),
            Some(BubbleInputUpdate::Invalid { session_id: invalid_session })
                if invalid_session == session_id
        ));
        assert!(matches!(
            state.on_tab_key_down(),
            TabKeyAction::PassThrough
        ));
        assert!(state.on_candidate_clicked(0, "@gmx.com").is_none());

        assert!(matches!(
            state.apply_input(BubbleInputEvent::Backspace),
            Some(BubbleInputUpdate::Valid { candidates, .. })
                if candidates == vec!["@gmail.com", "@gmx.com"]
        ));

        assert!(matches!(
            state.apply_input(BubbleInputEvent::Character(' ')),
            Some(BubbleInputUpdate::Invalid { .. })
        ));
        assert!(matches!(
            state.apply_input(BubbleInputEvent::Backspace),
            Some(BubbleInputUpdate::Valid { .. })
        ));

        let request = match state.on_tab_key_down() {
            TabKeyAction::StartAdoption(request) => request,
            other => panic!("expected adoption after recovery, got {other:?}"),
        };
        assert_eq!(request.typed_domain, "gm");
    }

    #[test]
    fn stale_timer_revisions_and_old_sessions_are_rejected() {
        let state = BubbleState::new();
        let first_session = state
            .begin_session(
                "zhang".to_string(),
                "g".to_string(),
                state.match_suffixes("g"),
                false,
                None,
            )
            .expect("first session");

        assert!(state.bump_auto_close_revision(Some(first_session)).is_none());
        state.mark_visible(first_session);
        let first_token = state
            .bump_auto_close_revision(Some(first_session))
            .expect("first timer token");
        let second_token = state
            .bump_auto_close_revision(Some(first_session))
            .expect("reset timer token");
        assert!(!state.is_auto_close_current(first_token));
        assert!(state.is_auto_close_current(second_token));
        assert!(!state.claim_auto_close(first_token));
        assert!(state.claim_auto_close(second_token));
        assert!(state
            .apply_input(BubbleInputEvent::Character('m'))
            .is_none());
        assert!(state.bump_auto_close_revision(None).is_none());

        let second_session = state
            .begin_session(
                "zhang".to_string(),
                String::new(),
                state.match_suffixes(""),
                false,
                None,
            )
            .expect("second session");
        assert_ne!(first_session, second_session);
        assert!(!state.is_auto_close_current(second_token));
    }

    #[test]
    fn unmatched_domain_stays_in_grace_until_backspaces_restore_candidates() {
        let state = BubbleState::new();
        let session_id = state
            .begin_session(
                "zhang".to_string(),
                String::new(),
                state.match_suffixes(""),
                false,
                None,
            )
            .expect("session");
        state.mark_visible(session_id);

        for _ in 0..6 {
            assert!(matches!(
                state.apply_input(BubbleInputEvent::Character('z')),
                Some(BubbleInputUpdate::Invalid { .. })
            ));
        }
        for remaining in (1..=6).rev() {
            let update = state
                .apply_input(BubbleInputEvent::Backspace)
                .expect("backspace update");
            if remaining == 1 {
                assert!(matches!(update, BubbleInputUpdate::Valid { candidates, .. } if !candidates.is_empty()));
            } else {
                assert!(matches!(update, BubbleInputUpdate::Invalid { .. }));
            }
        }
        assert!(matches!(
            state.apply_input(BubbleInputEvent::Character('g')),
            Some(BubbleInputUpdate::Valid { .. })
        ));
    }
}
