use super::{Ticker, fade_alpha, frame_interval, lid_closed};
use crate::config::{Config, Movement};
use std::thread;
use std::time::{Duration, Instant};
use x11rb::COPY_FROM_PARENT;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::render::{self, ConnectionExt as _, PictOp, Pictformat};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;

pub struct X11Backend {
  conn: x11rb::rust_connection::RustConnection,
  screen_num: usize,
}

impl X11Backend {
  pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
    let (conn, screen_num) = x11rb::connect(None).map_err(connect_error)?;
    Ok(Self { conn, screen_num })
  }
}

fn connect_error(error: x11rb::errors::ConnectError) -> String {
  let display = std::env::var("DISPLAY").unwrap_or_default();
  #[cfg(target_os = "macos")]
  return super::xquartz::no_connection(&display, &error);
  #[cfg(not(target_os = "macos"))]
  format!("cannot connect to the X server at DISPLAY={display}: {error}")
}

impl super::Backend for X11Backend {
  fn blink(&self, cfg: &Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut screen = self.conn.setup().roots[self.screen_num].clone();
    // setup() is a snapshot from connect time: read the current root size
    let root = self.conn.get_geometry(screen.root)?.reply()?;
    screen.width_in_pixels = root.width;
    screen.height_in_pixels = root.height;
    match cfg.movement() {
      Movement::Blink => blink_x11(&self.conn, &screen, cfg),
      Movement::Fill => fill_x11(&self.conn, &screen, cfg),
    }
  }
}

// Highest refresh rate among the active CRTCs, in mHz, from RandR. X11
// without a compositor gives no signal when a frame reaches the display, so
// frames are paced on this rate instead. None when RandR is missing or
// reports no active mode.
fn refresh_mhz(conn: &impl Connection, root: Window) -> Option<u32> {
  let res = conn
    .randr_get_screen_resources_current(root)
    .ok()?
    .reply()
    .ok()?;
  res
    .crtcs
    .iter()
    .filter_map(|&crtc| {
      conn
        .randr_get_crtc_info(crtc, res.config_timestamp)
        .ok()?
        .reply()
        .ok()
    })
    .filter(|crtc| crtc.mode != 0)
    .filter_map(|crtc| res.modes.iter().find(|m| m.id == crtc.mode))
    .filter_map(|mode| {
      let flags = mode.mode_flags;
      let mut lines = u64::from(mode.vtotal);
      if flags.contains(randr::ModeFlag::DOUBLE_SCAN) {
        lines *= 2;
      }
      if flags.contains(randr::ModeFlag::INTERLACE) {
        lines /= 2;
      }
      let dots = u64::from(mode.htotal) * lines;
      (dots > 0).then(|| (u64::from(mode.dot_clock) * 1000 / dots) as u32)
    })
    .max()
}

// `alpha` as the 16-bit value XRender paints with, to tell when a frame
// would look the same as the previous one
fn alpha_level(alpha: f32) -> u16 {
  (alpha.clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn intern(conn: &impl Connection, name: &str) -> u32 {
  conn
    .intern_atom(false, name.as_bytes())
    .unwrap()
    .reply()
    .unwrap()
    .atom
}

// XRender picture format of the root visual, needed to paint with alpha
fn root_pict_format(
  conn: &impl Connection,
  screen: &Screen,
) -> Result<Pictformat, Box<dyn std::error::Error>> {
  let reply = conn.render_query_pict_formats()?.reply()?;
  reply
    .screens
    .iter()
    .flat_map(|s| &s.depths)
    .flat_map(|d| &d.visuals)
    .find(|v| v.visual == screen.root_visual)
    .map(|v| v.format)
    .ok_or_else(|| "no XRender format for the root visual".into())
}

// Fading works without a compositor: the screen is copied into a pixmap
// before any overlay is shown, and each frame is composed off screen from
// that snapshot and the color blended over it (XRender OVER) at the current
// alpha. Everything stays server-side, so no pixels cross the socket.
//
// Without a compositor a window is drawn straight into the scanned-out
// framebuffer, so each frame must reach it as a single copy: drawing the
// snapshot and the color there separately lets the display scan out the
// uncolored snapshot in between, seen as a band rolling over the overlay.
struct Fader {
  snapshot: Pixmap,
  // where the frame is composed before being copied to the overlay
  back: Pixmap,
  back_picture: render::Picture,
  gc: Gcontext,
}

impl Fader {
  fn new(
    conn: &impl Connection,
    screen: &Screen,
    w: u16,
    h: u16,
  ) -> Result<Self, Box<dyn std::error::Error>> {
    let format = root_pict_format(conn, screen)?;
    let snapshot: Pixmap = conn.generate_id()?;
    let back: Pixmap = conn.generate_id()?;
    let back_picture: render::Picture = conn.generate_id()?;
    let gc: Gcontext = conn.generate_id()?;
    conn.create_pixmap(screen.root_depth, snapshot, screen.root, w, h)?;
    conn.create_pixmap(screen.root_depth, back, screen.root, w, h)?;
    conn.render_create_picture(
      back_picture,
      back,
      format,
      &render::CreatePictureAux::new(),
    )?;
    // IncludeInferiors: a copy from the root window otherwise skips every
    // child window, i.e. the whole desktop, and yields just the background
    conn.create_gc(
      gc,
      screen.root,
      &CreateGCAux::new().subwindow_mode(SubwindowMode::INCLUDE_INFERIORS),
    )?;
    conn.copy_area(screen.root, snapshot, gc, 0, 0, 0, 0, w, h)?;
    Ok(Self {
      snapshot,
      back,
      back_picture,
      gc,
    })
  }

  // composes the screen area at row `y` with `color` on top, then copies the
  // finished frame to the window in one operation
  fn present(
    &self,
    conn: &impl Connection,
    win: Window,
    color: render::Color,
    y: i16,
    w: u16,
    h: u16,
  ) -> Result<(), Box<dyn std::error::Error>> {
    let rect = Rectangle {
      x: 0,
      y,
      width: w,
      height: h,
    };
    conn.copy_area(self.snapshot, self.back, self.gc, 0, y, 0, y, w, h)?;
    conn.render_fill_rectangles(
      PictOp::OVER,
      self.back_picture,
      color,
      &[rect],
    )?;
    conn.copy_area(self.back, win, self.gc, 0, y, 0, 0, w, h)?;
    Ok(())
  }

  fn destroy(
    &self,
    conn: &impl Connection,
  ) -> Result<(), Box<dyn std::error::Error>> {
    conn.render_free_picture(self.back_picture)?;
    conn.free_pixmap(self.back)?;
    conn.free_pixmap(self.snapshot)?;
    conn.free_gc(self.gc)?;
    Ok(())
  }
}

// `color` at `alpha`, premultiplied as XRender expects
fn render_color(color: u32, alpha: f32) -> render::Color {
  let a = (alpha.clamp(0.0, 1.0) * 65535.0).round() as u32;
  let ch = |shift: u32| (((color >> shift) & 0xFF) * 257 * a / 65535) as u16;
  render::Color {
    red: ch(16),
    green: ch(8),
    blue: ch(0),
    alpha: a as u16,
  }
}

// an override-redirect overlay window with its drawing handles
struct Overlay {
  win: Window,
  gc: Gcontext,
  color: u32,
}

impl Overlay {
  // paints the overlay's area, `w` x `h` with the window at screen row
  // `y`, at the given opacity. Without a fader, alpha is ignored.
  fn paint(
    &self,
    conn: &impl Connection,
    fader: Option<&Fader>,
    y: i16,
    w: u16,
    h: u16,
    alpha: f32,
  ) -> Result<(), Box<dyn std::error::Error>> {
    match fader {
      None => {
        let rect = Rectangle {
          x: 0,
          y: 0,
          width: w,
          height: h,
        };
        conn.poly_fill_rectangle(self.win, self.gc, &[rect])?;
      }
      Some(f) => {
        let color = render_color(self.color, alpha);
        f.present(conn, self.win, color, y, w, h)?;
      }
    }
    Ok(())
  }

  fn destroy(
    &self,
    conn: &impl Connection,
  ) -> Result<(), Box<dyn std::error::Error>> {
    conn.destroy_window(self.win)?;
    conn.free_gc(self.gc)?;
    Ok(())
  }
}

// override-redirect window of the given size at the top-left corner, filled
// with `color`, invisible to input, not yet mapped
fn make_overlay(
  conn: &impl Connection,
  screen: &Screen,
  w: u16,
  h: u16,
  color: u32,
  bare: bool,
) -> Result<Overlay, Box<dyn std::error::Error>> {
  let win: Window = conn.generate_id()?;
  let gc: Gcontext = conn.generate_id()?;

  conn.create_window(
    COPY_FROM_PARENT as u8,
    win,
    screen.root,
    0,
    0,
    w,
    h,
    0,
    WindowClass::INPUT_OUTPUT,
    screen.root_visual,
    &if bare {
      CreateWindowAux::new().background_pixmap(x11rb::NONE)
    } else {
      CreateWindowAux::new().background_pixel(color)
    }
    .override_redirect(1),
  )?;

  conn.create_gc(gc, win, &CreateGCAux::new().foreground(color))?;

  // Empty input shape: the window is purely visual and never receives
  // clicks or keyboard input, so it can't steal or disturb window focus.
  conn.shape_rectangles(
    shape::SO::SET,
    shape::SK::INPUT,
    ClipOrdering::UNSORTED,
    win,
    0,
    0,
    &[],
  )?;

  let net_wm_window_type = intern(conn, "_NET_WM_WINDOW_TYPE");
  let net_wm_window_type_notification =
    intern(conn, "_NET_WM_WINDOW_TYPE_NOTIFICATION");
  conn.change_property32(
    PropMode::REPLACE,
    win,
    net_wm_window_type,
    AtomEnum::ATOM,
    &[net_wm_window_type_notification],
  )?;

  Ok(Overlay { win, gc, color })
}

fn blink_x11(
  conn: &impl Connection,
  screen: &Screen,
  cfg: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
  let w = screen.width_in_pixels;
  let h = screen.height_in_pixels;
  let color = cfg.color();
  let fade = cfg.fade();
  let opacity = cfg.opacity();
  let hold = super::hold(cfg);
  let sweep = cfg.animation_duration() / 2;
  let total = 2 * sweep + hold;
  let interval = frame_interval(refresh_mhz(conn, screen.root));

  // the snapshot must be taken before any overlay is mapped
  let fader = if fade.is_zero() && opacity >= 1.0 {
    None
  } else {
    Some(Fader::new(conn, screen, w, h)?)
  };

  let top = make_overlay(conn, screen, w, 1, color, fader.is_some())?;
  let bot = make_overlay(conn, screen, w, 1, color, fader.is_some())?;

  let lids = Lids {
    top,
    bot,
    w,
    h,
    half_h: h.div_ceil(2),
  };

  // first frame painted before mapping so no bare window ever shows
  lids.paint(conn, fader.as_ref(), 1, 0.0)?;
  conn.map_window(lids.top.win)?;
  conn.map_window(lids.bot.win)?;
  conn.flush()?;

  thread::sleep(Duration::from_millis(50));
  while let Ok(Some(_)) = conn.poll_for_event() {}

  animate(
    conn,
    total,
    interval,
    |elapsed, last: Option<(u16, u16)>| {
      let closed = lid_closed(elapsed, sweep, hold);
      let lid = ((lids.half_h as f32 * closed) as u16).max(1);
      let alpha = fade_alpha(elapsed, total, fade) * opacity;
      let frame = (lid, alpha_level(alpha));
      if last != Some(frame) {
        lids.paint(conn, fader.as_ref(), lid, alpha)?;
      }
      Ok(frame)
    },
  )?;

  lids.top.destroy(conn)?;
  lids.bot.destroy(conn)?;
  if let Some(f) = &fader {
    f.destroy(conn)?;
  }
  conn.flush()?;

  Ok(())
}

// covers the whole screen at once, holds, then uncovers. With fade, the
// cover ramps in before the hold and out after it.
fn fill_x11(
  conn: &impl Connection,
  screen: &Screen,
  cfg: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
  let w = screen.width_in_pixels;
  let h = screen.height_in_pixels;
  let color = cfg.color();
  let fade = cfg.fade();
  let opacity = cfg.opacity();
  let hold = super::hold(cfg);
  let total = fade + hold + fade;
  let interval = frame_interval(refresh_mhz(conn, screen.root));

  let fader = if fade.is_zero() && opacity >= 1.0 {
    None
  } else {
    Some(Fader::new(conn, screen, w, h)?)
  };
  let full = make_overlay(conn, screen, w, h, color, fader.is_some())?;

  full.paint(conn, fader.as_ref(), 0, w, h, 0.0)?;
  conn.map_window(full.win)?;
  conn.flush()?;

  animate(conn, total, interval, |elapsed, last: Option<u16>| {
    let alpha = fade_alpha(elapsed, total, fade) * opacity;
    let level = alpha_level(alpha);
    if last != Some(level) {
      full.paint(conn, fader.as_ref(), 0, w, h, alpha)?;
    }
    Ok(level)
  })?;
  while let Ok(Some(_)) = conn.poll_for_event() {}

  full.destroy(conn)?;
  if let Some(f) = &fader {
    f.destroy(conn)?;
  }
  conn.flush()?;

  Ok(())
}

// Runs `frame` once per display refresh until `total` has passed. `frame`
// gets the time elapsed since the start and what the previous call returned,
// paints only when the screen would change, and returns what it shows now.
// After each call the server has handled every request, so frames never
// queue up ahead of the display.
fn animate<C: Connection, F: PartialEq + Copy>(
  conn: &C,
  total: Duration,
  interval: Duration,
  mut frame: impl FnMut(
    Duration,
    Option<F>,
  ) -> Result<F, Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
  let start = Instant::now();
  let mut ticker = Ticker::new(interval);
  let mut last = None;
  loop {
    let elapsed = start.elapsed();
    if elapsed >= total {
      return Ok(());
    }
    let shown = frame(elapsed, last)?;
    if last != Some(shown) {
      conn.sync()?;
      last = Some(shown);
    }
    ticker.wait();
  }
}

struct Lids {
  top: Overlay,
  bot: Overlay,
  w: u16,
  h: u16,
  half_h: u16,
}

impl Lids {
  // both lids `lid` px tall, at opacity `alpha`
  fn paint(
    &self,
    conn: &impl Connection,
    fader: Option<&Fader>,
    lid: u16,
    alpha: f32,
  ) -> Result<(), Box<dyn std::error::Error>> {
    // on odd heights the top lid takes the middle row
    let bot_lid = lid.min(self.h / 2).max(1);
    let bot_y = self.h - bot_lid;

    conn.configure_window(
      self.top.win,
      &ConfigureWindowAux::new().y(0).height(lid as u32),
    )?;
    self.top.paint(conn, fader, 0, self.w, lid, alpha)?;

    conn.configure_window(
      self.bot.win,
      &ConfigureWindowAux::new()
        .y(bot_y as i32)
        .height(bot_lid as u32),
    )?;
    self
      .bot
      .paint(conn, fader, bot_y as i16, self.w, bot_lid, alpha)?;
    Ok(())
  }
}
