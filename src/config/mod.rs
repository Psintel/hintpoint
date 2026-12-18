//! Configuration: a TOML file, `-o key=value` overrides and `--help-config` (spec §6).
//!
//! Every key is described once, in [`KEYS`]; `--help-config` prints that table and
//! [`Config::apply_override`] accepts exactly those keys.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::pointer::WarpStrategy;
use crate::render::Rgba;

/// Exit code when the user cancels with Esc, unless `general.cancellation_status_code` says otherwise.
pub const DEFAULT_CANCEL_CODE: i32 = 0;

/// A selection mode (spec §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Tile,
    Recursive,
    Bisect,
    Split,
    Floating,
    Click,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tile => "tile",
            Self::Recursive => "recursive",
            Self::Bisect => "bisect",
            Self::Split => "split",
            Self::Floating => "floating",
            Self::Click => "click",
        }
    }

    /// Modes this build can run; the others fail fast with a clear message. `recursive` is
    /// hintpoint's own addition beyond the spec's five.
    pub fn implemented(self) -> bool {
        matches!(
            self,
            Self::Tile
                | Self::Recursive
                | Self::Bisect
                | Self::Split
                | Self::Floating
                | Self::Click
        )
    }
}

/// Parse a comma-separated mode list such as `tile,bisect,click`. `float` is accepted for `floating`.
pub fn parse_modes(s: &str) -> Result<Vec<Mode>, String> {
    let mut modes = Vec::new();
    for word in s.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        let mode = match word {
            "tile" => Mode::Tile,
            "recursive" => Mode::Recursive,
            "bisect" => Mode::Bisect,
            "split" => Mode::Split,
            "floating" | "float" => Mode::Floating,
            "click" => Mode::Click,
            other => {
                return Err(format!(
                    "unknown mode '{other}' (expected tile, recursive, bisect, split, floating or click)"
                ))
            }
        };
        modes.push(mode);
    }
    if modes.is_empty() {
        return Err("at least one mode is required".to_string());
    }
    Ok(modes)
}

/// Accepts both `modes = "tile,click"` and `modes = ["tile", "click"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeList(pub Vec<Mode>);

impl<'de> Deserialize<'de> for ModeList {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Seq(Vec<Mode>),
            Str(String),
        }
        match Raw::deserialize(d)? {
            Raw::Seq(modes) => {
                if modes.is_empty() {
                    return Err(serde::de::Error::custom("at least one mode is required"));
                }
                Ok(Self(modes))
            }
            Raw::Str(s) => parse_modes(&s).map(Self).map_err(serde::de::Error::custom),
        }
    }
}

/// Where selection starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartScope {
    All,
    Cursor,
    Output(String),
}

impl FromStr for StartScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "all" => Ok(Self::All),
            "cursor" => Ok(Self::Cursor),
            "" => Err("start scope must not be empty".to_string()),
            name => Ok(Self::Output(name.to_string())),
        }
    }
}

impl fmt::Display for StartScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => write!(f, "all"),
            Self::Cursor => write!(f, "cursor"),
            Self::Output(name) => write!(f, "{name}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    /// Linux evdev button code.
    pub fn evdev(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Middle => 0x112,
            Self::Right => 0x111,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

impl FromStr for MouseButton {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "left" => Ok(Self::Left),
            "middle" => Ok(Self::Middle),
            "right" => Ok(Self::Right),
            other => Err(format!(
                "unknown mouse button '{other}' (expected left, middle or right)"
            )),
        }
    }
}

/// Font size as `<min> <pct>% <max>`: a percentage of the region height, bounded by min and max.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontSizeSpec {
    pub min: f64,
    pub pct: f64,
    pub max: f64,
}

impl FontSizeSpec {
    pub const fn new(min: f64, pct: f64, max: f64) -> Self {
        Self { min, pct, max }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(format!(
                "font size '{s}' must be '<min> <pct>% <max>', e.g. '8 50% 100'"
            ));
        }
        let num = |i: usize| {
            parts[i]
                .parse::<f64>()
                .map_err(|_| format!("bad number '{}' in font size '{s}'", parts[i]))
        };
        let min = num(0)?;
        let pct_str = parts[1]
            .strip_suffix('%')
            .ok_or_else(|| format!("the middle term of font size '{s}' must end with '%'"))?;
        let pct: f64 = pct_str
            .parse()
            .map_err(|_| format!("bad percentage '{pct_str}' in font size '{s}'"))?;
        let max = num(2)?;
        if min <= 0.0 || pct <= 0.0 || max < min {
            return Err(format!(
                "font size '{s}' needs min > 0, pct > 0 and max >= min"
            ));
        }
        Ok(Self { min, pct, max })
    }

    /// Font size in logical pixels for a region of the given height.
    pub fn resolve(self, region_height: f64) -> f64 {
        (region_height * self.pct / 100.0).clamp(self.min, self.max)
    }
}

impl fmt::Display for FontSizeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}% {}", self.min, self.pct, self.max)
    }
}

impl<'de> Deserialize<'de> for FontSizeSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl Serialize for FontSizeSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct General {
    pub modes: ModeList,
    pub start_scope: String,
    pub home_row_keys: String,
    pub cancellation_status_code: i32,
    pub warp_strategy: WarpStrategy,
    pub debug: bool,
    /// Keys that confirm a selection (Enter/Space by default), comma-separated.
    pub confirm_keys: String,
    /// When the chain ends with the click mode, wait for a confirm key before clicking
    /// instead of clicking as soon as the selection completes.
    pub confirm_before_click: bool,
}

impl General {
    /// The confirm keys resolved to evdev codes. Validation guarantees every entry resolves;
    /// unresolvable entries are skipped so a session always has its keys.
    pub fn confirm_key_codes(&self) -> Vec<u32> {
        self.confirm_keys
            .split(',')
            .filter_map(|entry| crate::input::confirm_key_code(entry.trim()).ok())
            .collect()
    }
}

impl Default for General {
    fn default() -> Self {
        Self {
            modes: ModeList(vec![Mode::Tile, Mode::Click]),
            start_scope: "all".to_string(),
            home_row_keys: "asdfjkl;ghb".to_string(),
            cancellation_status_code: DEFAULT_CANCEL_CODE,
            warp_strategy: WarpStrategy::Auto,
            debug: false,
            confirm_keys: "enter,space,kpenter".to_string(),
            confirm_before_click: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct ModeTile {
    pub label_symbols: String,
    /// Target cell count per grid level; 0 follows the number of label symbols.
    pub grid_cells: usize,
    pub label_font_size: FontSizeSpec,
    pub label_color: Rgba,
    pub label_select_color: Rgba,
    pub unselectable_bg_color: Rgba,
    pub selectable_bg_color: Rgba,
    pub selectable_border_color: Rgba,
}

impl Default for ModeTile {
    fn default() -> Self {
        Self {
            label_symbols: "abcdefghijklmnopqrstuvwxyz".to_string(),
            grid_cells: 0,
            label_font_size: FontSizeSpec::new(8.0, 50.0, 100.0),
            label_color: Rgba::from_rgba8(0xff, 0xff, 0xff, 0xdd),
            label_select_color: Rgba::from_rgba8(0xff, 0xdd, 0x00, 0xdd),
            unselectable_bg_color: Rgba::from_rgba8(0x22, 0x22, 0x22, 0x99),
            selectable_bg_color: Rgba::from_rgba8(0x03, 0x03, 0x03, 0x44),
            selectable_border_color: Rgba::from_rgba8(0x04, 0x04, 0x04, 0xcc),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct ModeClick {
    pub button: MouseButton,
}

impl Default for ModeClick {
    fn default() -> Self {
        Self {
            button: MouseButton::Left,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct ModeBisect {
    /// The cut line that would be confirmed by Enter right now.
    pub marker_color: Rgba,
    /// Cut lines chosen earlier in this step, kept visible for orientation.
    pub cut_color: Rgba,
    /// Border of the region the bisect is working on.
    pub border_color: Rgba,
}

impl Default for ModeBisect {
    fn default() -> Self {
        Self {
            marker_color: Rgba::from_rgba8(0xff, 0xdd, 0x00, 0xdd),
            cut_color: Rgba::from_rgba8(0xcc, 0xcc, 0xcc, 0x99),
            border_color: Rgba::from_rgba8(0xff, 0xff, 0xff, 0xcc),
        }
    }
}

/// Split mode settings, copied from the configuration.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct ModeSplit {
    /// Lines of the halvings already chosen.
    pub cut_color: Rgba,
    /// Border of the region the split is halving.
    pub border_color: Rgba,
}

impl Default for ModeSplit {
    fn default() -> Self {
        Self {
            cut_color: Rgba::from_rgba8(0xcc, 0xcc, 0xcc, 0x99),
            border_color: Rgba::from_rgba8(0xff, 0xff, 0xff, 0xcc),
        }
    }
}

/// One region for floating mode, from a `[[regions]]` table.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RegionEntry {
    /// `WxH+X+Y` in global coordinates, or `@output:WxH+X+Y` in output-local coordinates.
    pub rect: String,
}

/// The font is embedded in the binary; a path here replaces it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct Render {
    /// TTF file for labels; empty means the font embedded in the binary.
    pub font_file: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "snake_case")]
pub struct Config {
    pub general: General,
    pub mode_tile: ModeTile,
    pub mode_bisect: ModeBisect,
    pub mode_split: ModeSplit,
    pub mode_click: ModeClick,
    pub render: Render,
    /// Regions for floating mode, from `[[regions]]` tables. Piped stdin replaces these.
    pub regions: Vec<RegionEntry>,
}

#[derive(Debug)]
pub enum ConfigError {
    Read(PathBuf, std::io::Error),
    Parse(String),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(path, e) => write!(f, "cannot read {}: {e}", path.display()),
            Self::Parse(msg) => write!(f, "invalid configuration: {msg}"),
            Self::Invalid(msg) => write!(f, "invalid configuration: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Description of one configuration key, printed by `--help-config`.
pub struct KeyMeta {
    pub key: &'static str,
    pub kind: &'static str,
    pub default: &'static str,
    pub help: &'static str,
}

/// Every configuration key, with its default and meaning.
pub const KEYS: &[KeyMeta] = &[
    KeyMeta { key: "general.modes", kind: "list", default: "tile,click", help: "Modes to chain, e.g. tile,bisect,click" },
    KeyMeta { key: "general.start_scope", kind: "string", default: "all", help: "Where selection starts: all, cursor, or an output name" },
    KeyMeta { key: "general.home_row_keys", kind: "string", default: "asdfjkl;ghb", help: "Exactly 11 keys: 8 to pick a sub-area in bisect mode, then left, right and middle click" },
    KeyMeta { key: "general.cancellation_status_code", kind: "integer", default: "0", help: "Exit code when cancelled with Esc" },
    KeyMeta { key: "general.warp_strategy", kind: "enum", default: "auto", help: "How the cursor is moved: auto, per-output or layout-absolute" },
    KeyMeta { key: "general.debug", kind: "boolean", default: "false", help: "Log Wayland events and warp verification to stderr" },
    KeyMeta { key: "mode_tile.label_symbols", kind: "string", default: "abcdefghijklmnopqrstuvwxyz", help: "Characters tile labels are built from; their count is the grid density unless mode_tile.grid_cells is set" },
    KeyMeta { key: "mode_tile.grid_cells", kind: "integer", default: "0", help: "Cells per grid level (0 = one per label symbol)" },
    KeyMeta { key: "general.confirm_keys", kind: "list", default: "enter,space,kpenter", help: "Keys that confirm a selection: enter, kpenter, space, tab or single characters" },
    KeyMeta { key: "general.confirm_before_click", kind: "boolean", default: "false", help: "Wait for a confirm key before the click mode clicks (select with the keys, then Enter)" },
    KeyMeta { key: "mode_tile.label_font_size", kind: "string", default: "8 50% 100", help: "Label size as <min> <pct>% <max>: a share of the tile height, bounded" },
    KeyMeta { key: "mode_tile.label_color", kind: "color", default: "#ffffffdd", help: "Label color on selectable tiles" },
    KeyMeta { key: "mode_tile.label_select_color", kind: "color", default: "#ffdd00dd", help: "Label color of the tiles matched by the typed label" },
    KeyMeta { key: "mode_tile.unselectable_bg_color", kind: "color", default: "#22222299", help: "Backdrop over areas that cannot be selected" },
    KeyMeta { key: "mode_tile.selectable_bg_color", kind: "color", default: "#03030344", help: "Fill of selectable tiles" },
    KeyMeta { key: "mode_tile.selectable_border_color", kind: "color", default: "#040404cc", help: "Border of selectable tiles" },
    KeyMeta { key: "mode_click.button", kind: "enum", default: "left", help: "Button pressed by the click mode: left, middle or right" },
    KeyMeta { key: "mode_bisect.marker_color", kind: "color", default: "#ffdd00dd", help: "Cut line confirmed by Enter" },
    KeyMeta { key: "mode_bisect.cut_color", kind: "color", default: "#cccccc99", help: "Cut lines chosen earlier in the same bisect" },
    KeyMeta { key: "mode_bisect.border_color", kind: "color", default: "#ffffffcc", help: "Border of the region the bisect is halving" },
    KeyMeta { key: "mode_split.cut_color", kind: "color", default: "#cccccc99", help: "Lines of the halvings already chosen in split mode" },
    KeyMeta { key: "mode_split.border_color", kind: "color", default: "#ffffffcc", help: "Border of the region the split is halving" },
    KeyMeta { key: "render.font_file", kind: "string", default: "", help: "TTF file for labels; empty uses the embedded font" },
];

fn parse_bool(v: &str, key: &str) -> Result<bool, String> {
    match v.trim() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!(
            "'{other}' is not a boolean (expected true or false) for {key}"
        )),
    }
}

fn parse_num<T: FromStr>(v: &str, key: &str, what: &str) -> Result<T, String> {
    v.trim()
        .parse()
        .map_err(|_| format!("'{v}' is not a valid {what} for {key}"))
}

impl Config {
    /// Load the configuration: defaults, then the file (if any), then the `-o` overrides in order.
    pub fn load(file: Option<&Path>, overrides: &[(String, String)]) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let path = match file {
            Some(p) => Some(p.to_path_buf()),
            None => default_path().filter(|p| p.exists()),
        };
        if let Some(path) = path {
            let text =
                std::fs::read_to_string(&path).map_err(|e| ConfigError::Read(path.clone(), e))?;
            cfg = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(format!("{}: {e}", path.display())))?;
        }
        for (key, value) in overrides {
            cfg.apply_override(key, value)
                .map_err(ConfigError::Invalid)?;
        }
        cfg.validate().map_err(ConfigError::Invalid)?;
        Ok(cfg)
    }

    /// Parse TOML text on top of the defaults, then apply overrides (used by tests).
    pub fn from_toml(text: &str, overrides: &[(&str, &str)]) -> Result<Self, ConfigError> {
        let mut cfg: Self = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        for (key, value) in overrides {
            cfg.apply_override(key, value)
                .map_err(ConfigError::Invalid)?;
        }
        cfg.validate().map_err(ConfigError::Invalid)?;
        Ok(cfg)
    }

    /// Set one key from a `-o key=value` pair.
    pub fn apply_override(&mut self, key: &str, value: &str) -> Result<(), String> {
        let key = key.trim();
        let v = value.trim();
        let t = &mut self.mode_tile;
        match key {
            "general.modes" => self.general.modes = ModeList(parse_modes(v)?),
            "general.start_scope" => self.general.start_scope = v.to_string(),
            "general.home_row_keys" => self.general.home_row_keys = v.to_string(),
            "general.cancellation_status_code" => {
                self.general.cancellation_status_code = parse_num(v, key, "integer")?
            }
            "general.warp_strategy" => {
                self.general.warp_strategy = v.parse().map_err(|e| format!("{key}: {e}"))?
            }
            "general.debug" => self.general.debug = parse_bool(v, key)?,
            "mode_tile.label_symbols" => t.label_symbols = v.to_string(),
            "mode_tile.grid_cells" => t.grid_cells = parse_num(v, key, "integer")?,
            "general.confirm_keys" => self.general.confirm_keys = v.to_string(),
            "general.confirm_before_click" => {
                self.general.confirm_before_click = parse_bool(v, key)?
            }
            "mode_tile.label_font_size" => t.label_font_size = FontSizeSpec::parse(v)?,
            "mode_tile.label_color" => t.label_color = Rgba::parse(v)?,
            "mode_tile.label_select_color" => t.label_select_color = Rgba::parse(v)?,
            "mode_tile.unselectable_bg_color" => t.unselectable_bg_color = Rgba::parse(v)?,
            "mode_tile.selectable_bg_color" => t.selectable_bg_color = Rgba::parse(v)?,
            "mode_tile.selectable_border_color" => t.selectable_border_color = Rgba::parse(v)?,
            "mode_click.button" => {
                self.mode_click.button = v.parse().map_err(|e| format!("{key}: {e}"))?
            }
            "mode_bisect.marker_color" => self.mode_bisect.marker_color = Rgba::parse(v)?,
            "mode_bisect.cut_color" => self.mode_bisect.cut_color = Rgba::parse(v)?,
            "mode_bisect.border_color" => self.mode_bisect.border_color = Rgba::parse(v)?,
            "mode_split.cut_color" => self.mode_split.cut_color = Rgba::parse(v)?,
            "mode_split.border_color" => self.mode_split.border_color = Rgba::parse(v)?,
            "render.font_file" => self.render.font_file = v.to_string(),
            other => {
                return Err(format!(
                    "unknown configuration key '{other}' (run --help-config to list the keys)"
                ))
            }
        }
        Ok(())
    }

    pub fn scope(&self) -> Result<StartScope, String> {
        self.general.start_scope.parse()
    }

    /// The confirm keys resolved to evdev codes. Validation guarantees every entry resolves;
    /// unresolvable entries are skipped so a session always has its keys.
    pub fn confirm_key_codes(&self) -> Vec<u32> {
        self.general.confirm_key_codes()
    }

    /// Distinct characters tile labels are built from.
    pub fn label_symbols(&self) -> Vec<char> {
        self.mode_tile.label_symbols.chars().collect()
    }

    /// Reject values that would make a session fail later, with a message naming the key.
    pub fn validate(&self) -> Result<(), String> {
        let keys: Vec<char> = self.general.home_row_keys.chars().collect();
        if keys.len() != 11 {
            return Err(format!(
                "general.home_row_keys must have exactly 11 characters, {} given",
                keys.len()
            ));
        }
        if let Some(dup) = first_duplicate(&keys) {
            return Err(format!(
                "general.home_row_keys contains '{dup}' more than once"
            ));
        }
        if keys
            .iter()
            .any(|c| crate::input::qwerty_char_to_evdev(*c).is_none())
        {
            return Err(
                "general.home_row_keys contains a key without a physical position".to_string(),
            );
        }
        self.general.start_scope.parse::<StartScope>()?;
        for mode in &self.general.modes.0 {
            if !mode.implemented() {
                return Err(format!(
                    "mode '{}' is not implemented in this build",
                    mode.name()
                ));
            }
        }
        let symbols = self.label_symbols();
        if symbols.is_empty() {
            return Err("mode_tile.label_symbols must not be empty".to_string());
        }
        if let Some(dup) = first_duplicate(&symbols) {
            return Err(format!(
                "mode_tile.label_symbols contains '{dup}' more than once"
            ));
        }
        for (index, region) in self.regions.iter().enumerate() {
            let what = format!("regions[{}].rect = {:?}", index, region.rect);
            crate::region::RegionSpec::parse(&region.rect).map_err(|e| format!("{what}: {e}"))?;
        }
        if self.mode_tile.grid_cells == 1 {
            return Err(
                "mode_tile.grid_cells must be 0 (follow the symbols) or at least 2".to_string(),
            );
        }
        let confirm: Vec<&str> = self
            .general
            .confirm_keys
            .split(',')
            .map(str::trim)
            .collect();
        if confirm.iter().any(|entry| entry.is_empty()) {
            return Err("general.confirm_keys must not contain empty entries".to_string());
        }
        for entry in &confirm {
            crate::input::confirm_key_code(entry)
                .map_err(|e| format!("general.confirm_keys: {e}"))?;
        }
        if self.general.confirm_keys.is_empty() {
            return Err("general.confirm_keys must not be empty".to_string());
        }
        Ok(())
    }
}

fn first_duplicate(items: &[char]) -> Option<char> {
    let mut seen = Vec::new();
    for &c in items {
        if seen.contains(&c) {
            return Some(c);
        }
        seen.push(c);
    }
    None
}

/// `$XDG_CONFIG_HOME/hintpoint/config.toml`, falling back to `~/.config/hintpoint/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("hintpoint").join("config.toml"))
}

/// Text printed by `--help-config`.
pub fn help_config() -> String {
    let mut out = String::new();
    out.push_str("hintpoint configuration\n");
    out.push_str("=======================\n\n");
    out.push_str("Config file: ");
    match default_path() {
        Some(p) => out.push_str(&p.display().to_string()),
        None => out.push_str("$XDG_CONFIG_HOME/hintpoint/config.toml"),
    }
    out.push_str(" (TOML), or the file given with -c.\n");
    out.push_str("Every key below can also be set on the command line: -o key=value\n\n");
    out.push_str(&format!(
        "{:<36} {:<26} {}\n",
        "KEY", "DEFAULT", "DESCRIPTION"
    ));
    out.push_str(&format!(
        "{} {} {}\n",
        "-".repeat(36),
        "-".repeat(26),
        "-".repeat(11)
    ));
    for k in KEYS {
        out.push_str(&format!("{:<36} {:<26} {}\n", k.key, k.default, k.help));
    }
    out.push_str("\nColors: #RGB, #RGBA, #RRGGBB or #RRGGBBAA (alpha last).\n");
    out.push_str("\nFloating mode regions come from piped stdin (one `WxH+X+Y` or\n");
    out.push_str(
        "`@output:WxH+X+Y` per line) or, without piped stdin, from the configuration:\n\n",
    );
    out.push_str("  [[regions]]\n  rect = \"800x600+100+50\"      # or @HDMI-A-1:800x600+100+50\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_mode_list_round_trips() {
        // Not Config::load: that reads the user's real configuration file.
        let cfg = Config::from_toml("", &[]).unwrap();
        assert_eq!(cfg.general.modes.0, vec![Mode::Tile, Mode::Click]);
        assert!(help_config().contains("general.modes"));
        assert!(help_config().contains("general.confirm_before_click"));
    }

    #[test]
    fn toml_file_and_overrides_apply_in_order() {
        let toml = r##"
[general]
modes = ["tile", "click"]
start_scope = "cursor"

[mode_tile]
tile_size = 300
label_color = "#12345678"
"##;
        let cfg = Config::from_toml(
            toml,
            &[
                ("mode_tile.label_color", "#abcdef12"),
                ("general.cancellation_status_code", "99"),
            ],
        )
        .unwrap();
        assert_eq!(
            cfg.mode_tile.label_color,
            Rgba::from_rgba8(0xab, 0xcd, 0xef, 0x12),
            "later override wins"
        );
        assert_eq!(cfg.scope().unwrap(), StartScope::Cursor);
        assert_eq!(cfg.general.cancellation_status_code, 99);
    }

    #[test]
    fn modes_accept_string_or_list_and_reject_unknown() {
        assert_eq!(
            parse_modes(" tile,click ").unwrap(),
            vec![Mode::Tile, Mode::Click]
        );
        assert_eq!(parse_modes("float").unwrap(), vec![Mode::Floating]);
        assert!(parse_modes("tile,nope").is_err());
        assert!(parse_modes("").is_err());
    }

    #[test]
    fn invalid_values_name_the_key() {
        let err = Config::from_toml("", &[("mode_tile.tile_size", "small")]).unwrap_err();
        assert!(err.to_string().contains("mode_tile.tile_size"), "{err}");
        let err = Config::from_toml("", &[("nope.key", "1")]).unwrap_err();
        assert!(
            err.to_string().contains("unknown configuration key"),
            "{err}"
        );
        let err = Config::from_toml("general.home_row_keys = \"short\"", &[]).unwrap_err();
        assert!(err.to_string().contains("home_row_keys"), "{err}");
        let err = Config::from_toml("", &[("general.modes", "tile,nope")]).unwrap_err();
        assert!(err.to_string().contains("unknown mode"), "{err}");
        let err = Config::from_toml("[[regions]]\nrect = \"wide\"\n", &[]).unwrap_err();
        assert!(err.to_string().contains("regions[0]"), "{err}");
    }

    #[test]
    fn font_size_spec_parses_and_resolves() {
        let spec = FontSizeSpec::parse("8 50% 100").unwrap();
        assert_eq!(spec.resolve(40.0), 20.0);
        assert_eq!(spec.resolve(2.0), 8.0, "bounded from below");
        assert_eq!(spec.resolve(1000.0), 100.0, "bounded from above");
        assert!(FontSizeSpec::parse("8 50 100").is_err());
        assert!(FontSizeSpec::parse("20 10% 5").is_err());
    }

    #[test]
    fn home_row_keys_must_be_distinct_and_known() {
        let err = Config::from_toml("general.home_row_keys = \"asdfghjkgaa\"", &[]).unwrap_err();
        assert!(err.to_string().contains("more than once"), "{err}");
        let err = Config::from_toml("general.home_row_keys = \"sdfghjkl;Ωa\"", &[]).unwrap_err();
        assert!(err.to_string().contains("physical position"), "{err}");
    }
}
