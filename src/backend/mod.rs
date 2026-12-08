#[cfg(not(target_os = "macos"))]
pub mod wayland;
pub mod x11;
#[cfg(target_os = "macos")]
pub mod xquartz;

use crate::config::{Config, Movement};
use std::thread;
use std::time::{Duration, Instant};

// default pause with the eye fully closed, between the two sweeps
pub const HOLD_MS: u64 = 150;
// time between frames when the display's refresh rate is unknown (60 Hz)
const FALLBACK_FRAME: Duration = Duration::from_micros(16_667);
// a reported refresh rate is trusted between 20 Hz and 500 Hz
const SLOWEST_FRAME: Duration = Duration::from_millis(50);
const FASTEST_FRAME: Duration = Duration::from_millis(2);

// time the screen stays fully covered: the configured `hold`, or per
// movement the pause between the sweeps for blink and, for fill, the wall
// time a whole blink would take
pub fn hold(cfg: &Config) -> Duration {
  cfg.hold().unwrap_or_else(|| match cfg.movement() {
    Movement::Blink => Duration::from_millis(HOLD_MS),
    Movement::Fill => cfg.animation_duration() + Duration::from_millis(HOLD_MS),
  })
}

// one refresh of a display running at `refresh_mhz` millihertz, or 60 Hz
// when the rate is unknown or not plausible
pub fn frame_interval(refresh_mhz: Option<u32>) -> Duration {
  refresh_mhz
    .filter(|&mhz| mhz > 0)
    .map(|mhz| Duration::from_nanos(1_000_000_000_000 / u64::from(mhz)))
    .filter(|t| (FASTEST_FRAME..=SLOWEST_FRAME).contains(t))
    .unwrap_or(FALLBACK_FRAME)
}

// how far the lids are shut, 0 to 1, at `elapsed` into a blink: closing over
// `sweep`, shut for `hold`, opening over another `sweep`. Driven by the wall
// clock, so a late frame shows where the lids should be by now and never
// stretches the blink.
pub fn lid_closed(elapsed: Duration, sweep: Duration, hold: Duration) -> f32 {
  let ease = |p: f32| {
    let p = p.clamp(0.0, 1.0);
    p * p * (3.0 - 2.0 * p)
  };
  if elapsed < sweep {
    ease(elapsed.as_secs_f32() / sweep.as_secs_f32())
  } else if elapsed < sweep + hold {
    1.0
  } else if sweep.is_zero() {
    0.0
  } else {
    1.0 - ease((elapsed - sweep - hold).as_secs_f32() / sweep.as_secs_f32())
  }
}

// Paces frames on a fixed grid of display refreshes, counted from the
// previous slot so the time spent drawing does not lengthen the next frame.
// A slot that is already past is skipped, never caught up with a burst.
pub struct Ticker {
  interval: Duration,
  next: Instant,
}

impl Ticker {
  pub fn new(interval: Duration) -> Self {
    Self {
      interval,
      next: Instant::now(),
    }
  }

  pub fn wait(&mut self) {
    self.next += self.interval;
    let now = Instant::now();
    if self.next > now {
      thread::sleep(self.next - now);
    } else {
      self.next = now;
    }
  }
}

// opacity envelope: ramps 0 -> 1 over the first `fade` of a sequence lasting
// `total`, and 1 -> 0 over the last `fade`. Always 1 when fading is off.
pub fn fade_alpha(elapsed: Duration, total: Duration, fade: Duration) -> f32 {
  if fade.is_zero() {
    return 1.0;
  }
  let edge = elapsed.min(total.saturating_sub(elapsed));
  (edge.as_secs_f32() / fade.as_secs_f32()).clamp(0.0, 1.0)
}

pub trait Backend {
  fn blink(&self, cfg: &Config) -> Result<(), Box<dyn std::error::Error>>;
}

pub enum DisplayServer {
  #[cfg(not(target_os = "macos"))]
  Wayland,
  X11,
}

pub fn detect() -> Result<DisplayServer, String> {
  #[cfg(not(target_os = "macos"))]
  if std::env::var("WAYLAND_DISPLAY").is_ok() {
    return Ok(DisplayServer::Wayland);
  }
  if std::env::var("DISPLAY").is_ok() {
    return Ok(DisplayServer::X11);
  }
  #[cfg(target_os = "macos")]
  return Err(xquartz::no_display());
  #[cfg(not(target_os = "macos"))]
  Err(
    "no display found: neither WAYLAND_DISPLAY nor DISPLAY is set".to_string(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  const MS: fn(u64) -> Duration = Duration::from_millis;

  #[test]
  fn lid_closed_follows_the_wall_clock() {
    let (sweep, hold) = (MS(300), MS(150));
    assert_eq!(lid_closed(MS(0), sweep, hold), 0.0);
    assert_eq!(lid_closed(MS(150), sweep, hold), 0.5);
    assert_eq!(lid_closed(MS(300), sweep, hold), 1.0);
    assert_eq!(lid_closed(MS(449), sweep, hold), 1.0);
    assert_eq!(lid_closed(MS(600), sweep, hold), 0.5);
    assert_eq!(lid_closed(MS(750), sweep, hold), 0.0);
    // a frame drawn long after the end shows open lids, not a late sweep
    assert_eq!(lid_closed(MS(5000), sweep, hold), 0.0);
  }

  #[test]
  fn lid_closed_without_sweep_only_holds() {
    assert_eq!(lid_closed(MS(0), MS(0), MS(150)), 1.0);
    assert_eq!(lid_closed(MS(150), MS(0), MS(150)), 0.0);
  }

  #[test]
  fn frame_interval_from_refresh_rate() {
    assert_eq!(
      frame_interval(Some(60_000)),
      Duration::from_nanos(16_666_666)
    );
    assert_eq!(
      frame_interval(Some(144_000)),
      Duration::from_nanos(6_944_444)
    );
    assert_eq!(frame_interval(None), FALLBACK_FRAME);
    assert_eq!(frame_interval(Some(0)), FALLBACK_FRAME);
    assert_eq!(frame_interval(Some(5_000)), FALLBACK_FRAME);
    assert_eq!(frame_interval(Some(1_000_000)), FALLBACK_FRAME);
  }
}
