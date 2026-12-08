use serde::{Deserialize, Deserializer};
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

pub const DEFAULT_SLEEP_SECS: u64 = 4 * 60;
// `animation_frames` predates `animation_duration_ms`: a sweep of n frames
// lasted n + 1 delays of LEGACY_FRAME_MS, which still sets the default length
pub const DEFAULT_ANIMATION_FRAMES: u32 = 20;
const LEGACY_FRAME_MS: u64 = 16;
pub const DEFAULT_COLOR: u32 = 0x000000;
pub const DEFAULT_MOVEMENT: Movement = Movement::Blink;
// fade in/out length in ms, 0 disables fading
pub const DEFAULT_FADE_MS: u64 = 0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Movement {
  // two lids sweep in from the top and bottom edges and meet in the middle
  Blink,
  // the whole screen is covered at once and held, no sweep
  Fill,
}

impl Movement {
  pub fn parse(s: &str) -> Option<Self> {
    match s {
      "blink" => Some(Self::Blink),
      "fill" => Some(Self::Fill),
      _ => None,
    }
  }

  pub fn name(self) -> &'static str {
    match self {
      Self::Blink => "blink",
      Self::Fill => "fill",
    }
  }
}

#[derive(Deserialize, Default)]
pub struct Config {
  pub sleep_secs: Option<u64>,
  pub animation_duration_ms: Option<u64>,
  pub animation_frames: Option<u32>,
  #[serde(default, deserialize_with = "one_or_many")]
  pub color: Option<Vec<String>>,
  pub movement: Option<String>,
  pub fade: Option<u64>,
  pub hold: Option<u64>,
  pub opacity: Option<i64>,
  // why the config file could not be used, reported by warnings()
  #[serde(skip)]
  load_error: Option<String>,
}

// `color` accepts a single hex string or an array of them
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
  One(String),
  Many(Vec<String>),
}

fn one_or_many<'de, D: Deserializer<'de>>(
  d: D,
) -> Result<Option<Vec<String>>, D::Error> {
  Ok(Option::<OneOrMany>::deserialize(d)?.map(|v| match v {
    OneOrMany::One(s) => vec![s],
    OneOrMany::Many(v) => v,
  }))
}

impl Config {
  pub fn load(path: &str) -> Self {
    let content = match std::fs::read_to_string(path) {
      Ok(s) => s,
      Err(_) => return Self::default(),
    };
    match toml::from_str(&content) {
      Ok(c) => c,
      // one line, with the line of the file where parsing stopped
      Err(e) => {
        let reason = e.message().trim().replace('\n', ", ");
        let load_error = match e.span() {
          Some(span) => {
            let line = content[..span.start].matches('\n').count() + 1;
            format!("line {line}: {reason}")
          }
          None => reason,
        };
        Self {
          load_error: Some(load_error),
          ..Self::default()
        }
      }
    }
  }

  // Problems of the effective configuration, one message each. The getters
  // fall back to the defaults without printing: main reports these once
  pub fn warnings(&self, path: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(e) = &self.load_error {
      warnings.push(format!(
        "config {path} is not valid TOML ({e}), using the defaults"
      ));
    }
    if let Some(m) = self.movement.as_deref()
      && Movement::parse(m).is_none()
    {
      warnings.push(format!(
        "movement \"{m}\" in {path} is not one of \"blink\" or \"fill\", \
         using \"{}\"",
        DEFAULT_MOVEMENT.name()
      ));
    }
    if let Some(opacity) = self.opacity
      && !(0..=100).contains(&opacity)
    {
      warnings.push(format!(
        "opacity {opacity} in {path} is not between 0 and 100, using 100"
      ));
    }
    let colors: Vec<&String> = self.color.iter().flatten().collect();
    let invalid: Vec<&&String> =
      colors.iter().filter(|c| parse_color(c).is_none()).collect();
    for c in &invalid {
      warnings.push(format!(
        "color \"{c}\" is not a hex color such as \"#ff0000\", skipped"
      ));
    }
    if !colors.is_empty() && invalid.len() == colors.len() {
      warnings.push(format!("no valid color left, using #{DEFAULT_COLOR:06X}"));
    }
    warnings
  }

  pub fn apply_overrides(&mut self, overrides: &CliOverrides) {
    if let Some(v) = overrides.sleep_secs {
      self.sleep_secs = Some(v);
    }
    // a length given on the command line beats both keys of the file
    if overrides.animation_duration_ms.is_some()
      || overrides.animation_frames.is_some()
    {
      self.animation_duration_ms = overrides.animation_duration_ms;
      self.animation_frames = overrides.animation_frames;
    }
    if let Some(ref v) = overrides.color {
      self.color = Some(v.clone());
    }
    if let Some(ref v) = overrides.movement {
      self.movement = Some(v.clone());
    }
    if let Some(v) = overrides.fade {
      self.fade = Some(v);
    }
    if let Some(v) = overrides.hold {
      self.hold = Some(v);
    }
    if let Some(v) = overrides.opacity {
      self.opacity = Some(v);
    }
  }

  pub fn sleep_secs(&self) -> u64 {
    self.sleep_secs.unwrap_or(DEFAULT_SLEEP_SECS)
  }

  // closing plus opening sweep, without the hold: `animation_duration_ms`
  // when set, otherwise the wall time `animation_frames` used to take
  pub fn animation_duration(&self) -> Duration {
    let ms = self.animation_duration_ms.unwrap_or_else(|| {
      let frames = self.animation_frames.unwrap_or(DEFAULT_ANIMATION_FRAMES);
      2 * (u64::from(frames) + 1) * LEGACY_FRAME_MS
    });
    Duration::from_millis(ms)
  }

  // fade in and fade out length; zero means no fade
  pub fn fade(&self) -> Duration {
    Duration::from_millis(self.fade.unwrap_or(DEFAULT_FADE_MS))
  }

  // time the screen stays fully covered, when set. The default depends on
  // the movement, see backend::hold
  pub fn hold(&self) -> Option<Duration> {
    self.hold.map(Duration::from_millis)
  }

  pub fn opacity(&self) -> f32 {
    self
      .opacity
      .filter(|opacity| (0..=100).contains(opacity))
      .unwrap_or(100) as f32
      / 100.0
  }

  // movement from config, or the default when missing or invalid
  pub fn movement(&self) -> Movement {
    self
      .movement
      .as_deref()
      .and_then(Movement::parse)
      .unwrap_or(DEFAULT_MOVEMENT)
  }

  // valid colors from config, or the default when none are valid
  pub fn colors(&self) -> Vec<u32> {
    let colors: Vec<u32> = self
      .color
      .iter()
      .flatten()
      .filter_map(|s| parse_color(s))
      .collect();
    if colors.is_empty() {
      vec![DEFAULT_COLOR]
    } else {
      colors
    }
  }

  // with more than one color, picks one at random on every call
  pub fn color(&self) -> u32 {
    let colors = self.colors();
    if colors.len() == 1 {
      return colors[0];
    }
    // std's RandomState is seeded randomly per process and its keys change on
    // every new(), which is enough entropy to pick a color without a rand crate
    let n = std::collections::hash_map::RandomState::new()
      .build_hasher()
      .finish();
    colors[(n % colors.len() as u64) as usize]
  }
}

pub fn parse_color(s: &str) -> Option<u32> {
  let s = s.trim_start_matches('#');
  u32::from_str_radix(s, 16).ok().filter(|&v| v <= 0xFFFFFF)
}

fn parse_opacity(s: &str) -> Result<i64, String> {
  let opacity: i64 = s
    .parse()
    .map_err(|_| "--opacity must be a number from 0 to 100".to_string())?;
  if !(0..=100).contains(&opacity) {
    return Err("--opacity must be a number from 0 to 100".to_string());
  }
  Ok(opacity)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn opacity_accepts_boundary_values() {
    assert_eq!(parse_opacity("0"), Ok(0));
    assert_eq!(parse_opacity("100"), Ok(100));
    assert_eq!(parse_opacity("60"), Ok(60));
  }

  #[test]
  fn opacity_rejects_values_outside_range() {
    assert!(parse_opacity("-1").is_err());
    assert!(parse_opacity("101").is_err());
    assert!(parse_opacity("999999999999999999999999").is_err());
  }

  #[test]
  fn config_opacity_out_of_range_warns_and_uses_default() {
    for value in ["-1", "101"] {
      let config: Config =
        toml::from_str(&format!("opacity = {value}")).unwrap();
      assert_eq!(config.opacity(), 1.0);
      assert_eq!(
        config.warnings("test.toml"),
        [format!(
          "opacity {value} in test.toml is not between 0 and 100, using 100"
        )]
      );
    }
  }

  #[test]
  fn animation_duration_defaults_to_the_legacy_frame_timing() {
    let config = Config::default();
    assert_eq!(config.animation_duration(), Duration::from_millis(672));
    let frames: Config = toml::from_str("animation_frames = 10").unwrap();
    assert_eq!(frames.animation_duration(), Duration::from_millis(352));
  }

  #[test]
  fn animation_duration_ms_wins_over_animation_frames() {
    let config: Config =
      toml::from_str("animation_frames = 10\nanimation_duration_ms = 400")
        .unwrap();
    assert_eq!(config.animation_duration(), Duration::from_millis(400));
  }

  #[test]
  fn cli_animation_length_replaces_both_config_keys() {
    let mut config: Config =
      toml::from_str("animation_duration_ms = 400").unwrap();
    config.apply_overrides(&CliOverrides {
      animation_frames: Some(10),
      ..CliOverrides::default()
    });
    assert_eq!(config.animation_duration(), Duration::from_millis(352));

    let mut config: Config = toml::from_str("animation_frames = 10").unwrap();
    config.apply_overrides(&CliOverrides {
      animation_duration_ms: Some(300),
      ..CliOverrides::default()
    });
    assert_eq!(config.animation_duration(), Duration::from_millis(300));
  }

  #[test]
  fn config_opacity_accepts_boundary_values() {
    let transparent: Config = toml::from_str("opacity = 0").unwrap();
    let opaque: Config = toml::from_str("opacity = 100").unwrap();
    assert_eq!(transparent.opacity(), 0.0);
    assert_eq!(opaque.opacity(), 1.0);
    assert!(transparent.warnings("test.toml").is_empty());
    assert!(opaque.warnings("test.toml").is_empty());
  }
}

#[derive(Default)]
pub struct CliOverrides {
  pub sleep_secs: Option<u64>,
  pub animation_duration_ms: Option<u64>,
  pub animation_frames: Option<u32>,
  pub color: Option<Vec<String>>,
  pub movement: Option<String>,
  pub fade: Option<u64>,
  pub hold: Option<u64>,
  pub opacity: Option<i64>,
}

pub struct Args {
  pub config_path: String,
  pub overrides: CliOverrides,
  pub count: Option<u64>,
}

pub fn default_config_path() -> String {
  let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
  format!("{home}/.config/augenblick/augenblick.toml")
}

pub fn parse_args() -> Result<Args, String> {
  let mut args = std::env::args().skip(1).peekable();
  let mut config_path = default_config_path();
  let mut overrides = CliOverrides::default();
  let mut count = None;

  while let Some(arg) = args.next() {
    match arg.as_str() {
      "-c" => {
        config_path = args.next().ok_or("-c requires a path")?;
      }
      "-n" => {
        let v = args.next().ok_or("-n requires a value")?;
        count = Some(v.parse().map_err(|_| "-n must be a number")?);
      }
      "--sleep_secs" => {
        let v = args.next().ok_or("--sleep_secs requires a value")?;
        overrides.sleep_secs =
          Some(v.parse().map_err(|_| "--sleep_secs must be a number")?);
      }
      "--animation_duration_ms" => {
        let v = args
          .next()
          .ok_or("--animation_duration_ms requires a value")?;
        overrides.animation_duration_ms = Some(
          v.parse()
            .map_err(|_| "--animation_duration_ms must be a number")?,
        );
      }
      "--animation_frames" => {
        let v = args.next().ok_or("--animation_frames requires a value")?;
        overrides.animation_frames = Some(
          v.parse()
            .map_err(|_| "--animation_frames must be a number")?,
        );
      }
      "--color" => {
        let v = args.next().ok_or("--color requires a value")?;
        overrides.color.get_or_insert_with(Vec::new).push(v);
      }
      "--fade" => {
        let v = args.next().ok_or("--fade requires a value")?;
        overrides.fade =
          Some(v.parse().map_err(|_| "--fade must be a number")?);
      }
      "--hold" => {
        let v = args.next().ok_or("--hold requires a value")?;
        overrides.hold =
          Some(v.parse().map_err(|_| "--hold must be a number")?);
      }
      "--opacity" => {
        let v = args.next().ok_or("--opacity requires a value")?;
        overrides.opacity = Some(parse_opacity(&v)?);
      }
      "--movement" => {
        let v = args.next().ok_or("--movement requires a value")?;
        if Movement::parse(&v).is_none() {
          return Err(format!(
            "--movement must be 'blink' or 'fill', got '{v}'"
          ));
        }
        overrides.movement = Some(v);
      }
      "--version" | "-V" => {
        println!("augenblick {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
      }
      "--help" | "-h" => {
        println!(concat!(
          "Usage: augenblick [OPTIONS]\n",
          "\n",
          "Options:\n",
          "  -c <path>               config file (default: ~/.config/augenblick/augenblick.toml)\n",
          "  -n <n>                  number of blinks, then exit (default: run forever)\n",
          "  --sleep_secs <n>        seconds between blinks (default: 240)\n",
          "  --animation_duration_ms <ms>\n",
          "                          closing plus opening sweep, without the hold (default: 672)\n",
          "  --animation_frames <n>  older way to set the duration, as (n + 1) x 32 ms;\n",
          "                          ignored when --animation_duration_ms is set\n",
          "  --color <hex>           eyelid color, e.g. #ff0000 (default: #000000);\n",
          "                          repeatable, each blink picks one at random\n",
          "  --movement <name>       blink: lids sweep in from top and bottom (default);\n",
          "                          fill: the whole screen is covered at once, no sweep\n",
          "  --fade <ms>             fade in and out over this many milliseconds (default: 0, off)\n",
          "  --hold <ms>             time the screen stays fully covered\n",
          "                          (default: 150 for blink, the length of a blink for fill)\n",
          "  --opacity <percent>     overlay opacity, 0-100 (default: 100)\n",
          "  -V, --version           print version\n",
          "  -h, --help              show this help",
        ));
        std::process::exit(0);
      }
      other => return Err(format!("unknown argument: {other}")),
    }
  }

  Ok(Args {
    config_path,
    overrides,
    count,
  })
}
