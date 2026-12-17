use super::{Outcome, ToggleKind, HAND_RETRY_AFTER};
use crate::labels::match_label;
use crate::meeting::{actuate, locate_control, MeetingCache};
use std::time::{Duration, Instant};
use uiautomation::{types::UIProperty, UIAutomation};

pub(crate) struct Observation {
    hwnd: isize,
    at: Instant,
    kind: ToggleKind,
    value: bool,
    source: &'static str,
}

impl Observation {
    pub(crate) fn parse(
        hwnd: isize,
        at: Instant,
        id: &str,
        property: UIProperty,
        text: &str,
    ) -> Option<Self> {
        let (kind, source) = match (id, property) {
            ("microphone-button", UIProperty::Name) => (ToggleKind::Mute, "uia-label"),
            ("video-button", UIProperty::Name) => (ToggleKind::Camera, "uia-label"),
            ("raisehands-button", UIProperty::FullDescription) => {
                (ToggleKind::Hand, "uia-full-description")
            }
            _ => return None,
        };
        Some(Self {
            hwnd,
            at,
            kind,
            value: match_label(text, kind.labels())?,
            source,
        })
    }
}

pub(super) struct Confirmation {
    pub(super) kind: ToggleKind,
    target: bool,
    hwnd: Option<isize>,
    invoked: Instant,
    started: Instant,
    source: String,
    next: Instant,
    deadline: Instant,
    retries: u8,
    action_ms: u128,
}

impl Confirmation {
    pub(super) fn new(
        kind: ToggleKind,
        target: bool,
        hwnd: Option<isize>,
        invoked: Instant,
        source: String,
    ) -> Self {
        let started = Instant::now();
        Self {
            kind,
            target,
            hwnd,
            invoked,
            started,
            source,
            // One missed-event reconciliation before the final deadline.
            next: started
                + if kind == ToggleKind::Hand {
                    HAND_RETRY_AFTER
                } else {
                    Duration::from_millis(300)
                },
            deadline: started + kind.confirm_timeout(),
            retries: 0,
            action_ms: started.duration_since(invoked).as_millis(),
        }
    }

    pub(super) fn accepts(&self, event: &Observation) -> bool {
        self.hwnd == Some(event.hwnd)
            && self.kind == event.kind
            && self.target == event.value
            && self.source == event.source
            && event.at >= self.invoked
            && event.at <= self.deadline
    }

    pub(super) fn confirmed(&self) -> Outcome {
        Outcome {
            ok: true,
            observed: Some(self.target),
            state_source: Some(self.source.clone()),
            reason: None,
            action_ms: self.action_ms,
            confirm_ms: self.started.elapsed().as_millis(),
            retries: self.retries,
        }
    }

    pub(super) fn remaining(&self) -> Duration {
        self.next.saturating_duration_since(Instant::now())
    }

    pub(super) fn reconcile(
        &mut self,
        automation: &UIAutomation,
        cache: &mut MeetingCache,
    ) -> Option<Outcome> {
        // A read started before the deadline may block while a valid event arrives.
        let final_read = Instant::now() >= self.deadline;
        let aid = self.kind.control_id();
        cache.drop_elem(aid);
        let element = locate_control(automation, cache, aid);
        let mut failed = Outcome::failed("confirmation-timeout");
        self.next = self.deadline;
        if let Some(element) = element {
            cache.drop_elem(aid);
            if cache.hwnd != self.hwnd {
                return Some(Outcome::failed("meeting-changed"));
            }
            let signal = self.kind.signal(&element);
            if signal.value == Some(self.target) {
                self.source = signal.source;
                return Some(self.confirmed());
            }
            if self.kind == ToggleKind::Hand
                && self.retries < 2
                && Instant::now() < self.deadline
                && signal.available
                && signal.value == Some(!self.target)
                && signal.source == "uia-full-description"
            {
                let retry = Instant::now();
                let _ = actuate(&element);
                self.action_ms += retry.elapsed().as_millis();
                self.retries += 1;
                if self.retries < 2 {
                    self.next = (retry + HAND_RETRY_AFTER).min(self.deadline);
                }
            }
            failed.observed = signal.value;
            failed.state_source = Some(signal.source);
        }
        if !final_read {
            return None;
        }
        failed.action_ms = self.action_ms;
        failed.confirm_ms = self.started.elapsed().as_millis();
        failed.retries = self.retries;
        Some(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_window_and_matching_transition_can_confirm() {
        let invoked = Instant::now();
        let pending =
            Confirmation::new(ToggleKind::Mute, true, Some(7), invoked, "uia-label".into());
        let event = |hwnd, at, text| {
            Observation::parse(hwnd, at, "microphone-button", UIProperty::Name, text).unwrap()
        };
        assert!(pending.accepts(&event(7, invoked, "Unmute mic")));
        assert!(!pending.accepts(&event(7, invoked, "Mute mic")));
        assert!(!pending.accepts(&event(8, invoked, "Unmute mic")));
        assert!(!pending.accepts(&event(7, invoked - Duration::from_millis(1), "Unmute mic")));
        assert!(!pending.accepts(&event(
            7,
            pending.deadline + Duration::from_millis(1),
            "Unmute mic"
        )));
        let camera = Observation::parse(
            7,
            invoked,
            "video-button",
            UIProperty::Name,
            "Turn camera off",
        )
        .unwrap();
        assert!(!pending.accepts(&camera));
    }

    #[test]
    fn hand_requires_full_description_and_matching_initial_source() {
        let invoked = Instant::now();
        let parse = |property| {
            Observation::parse(
                7,
                invoked,
                "raisehands-button",
                property,
                "Lower your hand. Has context menu",
            )
        };
        assert!(parse(UIProperty::Name).is_none());
        let event = parse(UIProperty::FullDescription).unwrap();
        let pending = |source: &str| {
            Confirmation::new(ToggleKind::Hand, true, Some(7), invoked, source.into())
        };
        assert!(pending("uia-full-description").accepts(&event));
        assert!(!pending("uia-toggle").accepts(&event));
    }
}
