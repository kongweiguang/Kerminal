//! Bind the input method combination with immutable terminals. This prevents the text callback from attempting to determine the target based on the current focus.
//!
//! @author kongweiguang

use kerminal_application::sessions::UiSessionBinding;

/// It identifies the generation of a text; different generations distinguish between consecutive inputs within the same session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImeCompositionBinding {
    session: UiSessionBinding,
    generation: u64,
}

impl ImeCompositionBinding {
    /// It returns the complete session, owner, and generation at the start of the combination. The caller can use this information to verify the submitted target.
    pub fn session(&self) -> &UiSessionBinding {
        &self.session
    }

    /// Returns the continuously increasing generation within the current handler, used to reject old combination callbacks.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// The message will still be sent through the unique SessionService-based input path. The binding verification process is handled by the text provided for validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImeBoundText {
    pub session: UiSessionBinding,
    pub text: String,
    pub source: ImeTextSource,
}

/// The text source is used to ensure that the caller understands the semantics of the input protocol. The IME state is not inferred from the screen content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImeTextSource {
    Plain,
    Composition { generation: u64 },
}

/// The input callback has passed a clear binding check; neither Stale nor Unbound should be delivered to any session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImeInputDecision {
    Accepted(ImeBoundText),
    Stale { expected: UiSessionBinding },
    Unbound,
    CompositionActive,
}

/// It represents the state of an IME handler that is associated with a single, immutable UI session binding.
///
/// Every time the pane owner or session generation changes, a new state instance should be created.
/// Do not reuse this state as a variable alias that serves as a global focus. Otherwise, late
/// platform callbacks may be misinterpreted as ordinary text that serves as a new focus.
#[derive(Debug)]
pub struct TerminalImeState {
    handler_session: UiSessionBinding,
    next_generation: u64,
    active: Option<ImeCompositionBinding>,
}

impl TerminalImeState {
    /// Create input states that are used only for a single session/pane/generation, without attempting to infer the current target value during submission.
    pub fn new(handler_session: UiSessionBinding) -> Self {
        Self {
            handler_session,
            next_generation: 0,
            active: None,
        }
    }

    /// Returns the target that was associated with this handler when it was created. The Root can use this information to determine whether the pane is still alive.
    pub fn handler_session(&self) -> &UiSessionBinding {
        &self.handler_session
    }

    /// Start combining or updating elements from the same combination. Consecutive pre-edits with the same handler can share the same generation number.
    pub fn begin_or_update_composition(&mut self) -> ImeCompositionBinding {
        if let Some(active) = &self.active {
            return active.clone();
        }

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let binding = ImeCompositionBinding {
            session: self.handler_session.clone(),
            generation: self.next_generation,
        };
        self.active = Some(binding.clone());
        binding
    }

    /// Current bindings are submitted based on the platform/window in which they were confirmed. Text that is outdated, no longer valid, or has no source will not be processed at all.
    pub fn commit_composition(
        &mut self,
        token: Option<&ImeCompositionBinding>,
        current_session: Option<&UiSessionBinding>,
        text: &str,
    ) -> ImeInputDecision {
        let Some(token) = token else {
            return ImeInputDecision::Unbound;
        };

        let is_current_composition = self.active.as_ref() == Some(token);
        let targets_current_session = token.session() == self.handler_session()
            && current_session == Some(&self.handler_session);
        if !is_current_composition || !targets_current_session {
            if is_current_composition {
                self.active = None;
            }
            return ImeInputDecision::Stale {
                expected: token.session().clone(),
            };
        }

        self.active = None;
        ImeInputDecision::Accepted(ImeBoundText {
            session: token.session().clone(),
            text: text.to_owned(),
            source: ImeTextSource::Composition {
                generation: token.generation,
            },
        })
    }

    /// When accepting regular platform texts, it is still necessary to ensure precise handler bindings. Text events that may be duplicated during combination should be rejected.
    pub fn accept_plain_text(
        &self,
        current_session: Option<&UiSessionBinding>,
        text: &str,
    ) -> ImeInputDecision {
        if current_session != Some(&self.handler_session) {
            return ImeInputDecision::Stale {
                expected: self.handler_session.clone(),
            };
        }
        if self.active.is_some() {
            return ImeInputDecision::CompositionActive;
        }

        ImeInputDecision::Accepted(ImeBoundText {
            session: self.handler_session.clone(),
            text: text.to_owned(),
            source: ImeTextSource::Plain,
        })
    }

    /// When the focus moves away from the fixed handler, the current combination is canceled. It’s better to name it separately to prevent the caller from misunderstanding it as the end of a session.
    ///
    /// @author kongweiguang
    pub fn cancel_for_focus_loss(&mut self) -> Option<ImeCompositionBinding> {
        self.active.take()
    }

    /// When the associated pane is closed, the combination is canceled, and the token is returned to the owner so that the owner can continue to identify the old callbacks during the resource cleanup process.
    ///
    /// @author kongweiguang
    pub fn cancel_for_close(&mut self) -> Option<ImeCompositionBinding> {
        self.active.take()
    }
}
