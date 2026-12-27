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

#[derive(Debug)]
struct BubbleSession {
    id: u64,
    local: String,
    typed_domain: String,
    candidates: Vec<String>,
    selected_suffix: String,
    visible: bool,
    handling_adoption: bool,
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
            typed_domain,
            candidates,
            selected_suffix,
            visible: false,
            handling_adoption: false,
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
        if !session.visible || session.handling_adoption {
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
}
