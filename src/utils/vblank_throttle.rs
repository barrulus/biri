//! VBlank throttling.
//!
//! Some buggy drivers deliver VBlanks way earlier than necessary. This helper throttles the VBlank
//! in such cases to avoid tearing and to get more consistent timings.

use std::time::Duration;

use calloop::timer::{TimeoutAction, Timer};
use calloop::{LoopHandle, RegistrationToken};

use crate::niri::State;

#[derive(Debug)]
pub struct VBlankThrottle {
    event_loop: LoopHandle<'static, State>,
    last_vblank_timestamp: Option<Duration>,
    throttle_timer_token: Option<RegistrationToken>,
    printed_warning: bool,
    output_name: String,
}

impl VBlankThrottle {
    pub fn new(event_loop: LoopHandle<'static, State>, output_name: String) -> Self {
        Self {
            event_loop,
            last_vblank_timestamp: None,
            throttle_timer_token: None,
            printed_warning: false,
            output_name,
        }
    }

    pub fn throttle(
        &mut self,
        refresh_interval: Option<Duration>,
        timestamp: Duration,
        now: Duration,
        mut call_vblank: impl FnMut(&mut State) + 'static,
    ) -> bool {
        if let Some(token) = self.throttle_timer_token.take() {
            self.event_loop.remove(token);
        }

        if let Some((last, refresh)) = Option::zip(self.last_vblank_timestamp, refresh_interval) {
            let passed = timestamp.saturating_sub(last);
            if passed < refresh / 2 {
                if !self.printed_warning {
                    self.printed_warning = true;
                    warn!(
                        "output {} running faster than expected, throttling vblanks: \
                         expected refresh {refresh:?}, got vblank after {passed:?}",
                        self.output_name
                    );
                }

                // The event can already have spent part of the interval in
                // the DRM queue. Don't add that latency a second time.
                let remaining = throttle_delay(refresh, passed, timestamp, now);
                let token = self
                    .event_loop
                    .insert_source(Timer::from_duration(remaining), move |_, _, state| {
                        call_vblank(state);
                        TimeoutAction::Drop
                    })
                    .unwrap();
                self.throttle_timer_token = Some(token);
                return true;
            }
        }

        self.last_vblank_timestamp = Some(timestamp);
        false
    }
}

impl Drop for VBlankThrottle {
    fn drop(&mut self) {
        // A disconnected output's CRTC can be reused before this timer fires.
        if let Some(token) = self.throttle_timer_token.take() {
            self.event_loop.remove(token);
        }
    }
}

fn throttle_delay(
    refresh: Duration,
    passed: Duration,
    timestamp: Duration,
    now: Duration,
) -> Duration {
    (refresh - passed).saturating_sub(now.saturating_sub(timestamp))
}

#[test]
fn early_vblank_accounts_for_dispatch_latency() {
    let ms = Duration::from_millis;
    let delay = |now| throttle_delay(ms(8), ms(2), ms(102), ms(now));
    assert_eq!(delay(101), ms(6));
    assert_eq!(delay(102), ms(6));
    assert_eq!(delay(105), ms(3));
    assert_eq!(delay(110), Duration::ZERO);
}
