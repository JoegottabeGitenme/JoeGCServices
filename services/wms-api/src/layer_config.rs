//! Layer configuration loader.
//!
//! Loads layer configuration from YAML files in config/layers/ directory.
//! This provides a single source of truth for which layers are exposed via WMS/WMTS,
//! including their style file mappings, units, and level definitions.

use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use tracing::{info, warn};

/// Unit conversion types supported by the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitConversion {
    /// Kelvin to Celsius: C = K - 273.15
    KToC,
    /// Kelvin to Fahrenheit: F = (K - 273.15) * 9/5 + 32
    KToF,
    /// Pascal to hectoPascal: hPa = Pa / 100
    PaToHPa,
    /// Meters to kilometers: km = m / 1000
    MToKm,
    /// Meters per second to miles per hour: mph = m/s * 2.237
    MsToMph,
    /// Meters to feet: ft = m / 0.3048
    MToFt,
    /// Meters to kilofeet: kft = m / 304.8
    MToKft,
    /// Meters to inches: in = m / 0.0254
    MToIn,
    /// Meters per second to knots: kt = m/s * 3600 / 1852
    MsToKt,
    /// Fraction (0-1) to percent: % = fraction * 100
    FractionToPercent,
    /// No conversion needed
    None,
}

impl UnitConversion {
    /// Every conversion name accepted in layer YAML (`units.conversion`).
    /// `config/models/validate.py` (`VALID_CONVERSIONS`) must not accept a name
    /// that is missing here; a test keeps the two lists in step.
    pub const KNOWN_NAMES: &'static [&'static str] = &[
        "none",
        "K_to_C",
        "K_to_F",
        "Pa_to_hPa",
        "Pa_to_mb",
        "m_to_km",
        "m_to_ft",
        "m_to_kft",
        "m_to_in",
        "ms_to_kt",
        "ms_to_mph",
        "fraction_to_percent",
    ];

    /// Parse a conversion name from config; `None` for a name this build does
    /// not know. An unknown name must never be treated as "no conversion" while
    /// keeping the display unit: that labels unconverted values with the wrong
    /// unit (1500 m shown as "1500 ft").
    pub fn try_from_name(s: &str) -> Option<Self> {
        Some(match s {
            "none" => Self::None,
            "K_to_C" => Self::KToC,
            "K_to_F" => Self::KToF,
            // 1 hPa = 1 mb
            "Pa_to_hPa" | "Pa_to_mb" => Self::PaToHPa,
            "m_to_km" => Self::MToKm,
            "m_to_ft" => Self::MToFt,
            "m_to_kft" => Self::MToKft,
            "m_to_in" => Self::MToIn,
            "ms_to_kt" => Self::MsToKt,
            "ms_to_mph" => Self::MsToMph,
            "fraction_to_percent" => Self::FractionToPercent,
            _ => return None,
        })
    }

    /// Parse a conversion name from config (unknown names give `None`-conversion;
    /// prefer [`try_from_name`](Self::try_from_name) where the caller can react).
    pub fn from_str(s: &str) -> Self {
        Self::try_from_name(s).unwrap_or(Self::None)
    }

    /// Apply the unit conversion to a value
    pub fn apply(&self, value: f64) -> f64 {
        match self {
            Self::KToC => value - 273.15,
            Self::KToF => (value - 273.15) * 9.0 / 5.0 + 32.0,
            Self::PaToHPa => value / 100.0,
            Self::MToKm => value / 1000.0,
            Self::MsToMph => value * 2.23694,
            Self::MToFt => value / 0.3048,
            Self::MToKft => value / 304.8,
            Self::MToIn => value / 0.0254,
            Self::MsToKt => value * 3600.0 / 1852.0,
            Self::FractionToPercent => value * 100.0,
            Self::None => value,
        }
    }

    /// Infer the conversion needed based on native and display units.
    ///
    /// This allows the system to automatically determine conversions when
    /// native units come from Zarr metadata and display units from layer config.
    ///
    /// # Arguments
    /// * `native` - Native units from the data source (e.g., "K", "Pa")
    /// * `display` - Desired display units (e.g., "°C", "hPa")
    ///
    /// # Returns
    /// The appropriate UnitConversion, or None if units are the same or unknown
    pub fn infer(native: &str, display: &str) -> Self {
        // Normalize display string (handle unicode symbols)
        let display_normalized = display.replace("°C", "C").replace("°F", "F").to_uppercase();
        let native_upper = native.to_uppercase();

        match (native_upper.as_str(), display_normalized.as_str()) {
            // Temperature: Kelvin to Celsius
            ("K", "C") | ("K", "CELSIUS") => Self::KToC,
            // Temperature: Kelvin to Fahrenheit
            ("K", "F") | ("K", "FAHRENHEIT") => Self::KToF,
            // Pressure: Pascal to hectoPascal
            ("PA", "HPA") | ("PA", "HECTOPASCAL") | ("PA", "MB") | ("PA", "MBAR") => Self::PaToHPa,
            // Distance: meters to kilometers
            ("M", "KM") | ("M", "KILOMETERS") => Self::MToKm,
            // Speed: meters per second to miles per hour
            ("M/S", "MPH") | ("M/S", "MI/H") => Self::MsToMph,
            // Distance: meters to feet / kilofeet / inches
            ("M", "FT") | ("M", "FEET") => Self::MToFt,
            ("M", "KFT") => Self::MToKft,
            ("M", "IN") | ("M", "INCHES") => Self::MToIn,
            // Speed: meters per second to knots
            ("M/S", "KT") | ("M/S", "KTS") | ("M/S", "KNOTS") => Self::MsToKt,
            // Proportion (0-1) to percent
            ("FRACTION", "%") | ("FRACTION", "PERCENT") | ("PROPORTION", "%") => {
                Self::FractionToPercent
            }
            // Same units - no conversion
            _ if native_upper == display_normalized => Self::None,
            // Unknown combination - no conversion
            _ => Self::None,
        }
    }

    /// Get the display unit symbol for a given conversion
    pub fn display_symbol(&self) -> &'static str {
        match self {
            Self::KToC => "°C",
            Self::KToF => "°F",
            Self::PaToHPa => "hPa",
            Self::MToKm => "km",
            Self::MsToMph => "mph",
            Self::MToFt => "ft",
            Self::MToKft => "kft",
            Self::MToIn => "in",
            Self::MsToKt => "kt",
            Self::FractionToPercent => "%",
            Self::None => "",
        }
    }
}

/// Unit configuration for a layer
#[derive(Debug, Clone)]
pub struct UnitConfig {
    /// Native units from the data source (e.g., "K", "Pa")
    pub native: String,
    /// Display units for users (e.g., "C", "hPa")
    pub display: String,
    /// Conversion function to apply
    pub conversion: UnitConversion,
}

impl Default for UnitConfig {
    fn default() -> Self {
        Self {
            native: String::new(),
            display: String::new(),
            conversion: UnitConversion::None,
        }
    }
}

impl UnitConfig {
    /// Build the unit config of one layer from its YAML `units` block.
    ///
    /// A conversion name this build does not know is reported and the layer falls
    /// back to showing its NATIVE unit: the value cannot be converted, so the only
    /// honest label is the unit it is actually in. (Silently ignoring the name
    /// while keeping `display` is what labelled metres as "ft" / "in".)
    pub fn from_yaml_fields(
        layer_id: &str,
        native: Option<String>,
        display: Option<String>,
        conversion: Option<String>,
    ) -> Self {
        let native = native.unwrap_or_default();
        let display = display.unwrap_or_default();
        match conversion.as_deref().map(UnitConversion::try_from_name) {
            None => Self {
                native,
                display,
                conversion: UnitConversion::None,
            },
            Some(Some(conversion)) => Self {
                native,
                display,
                conversion,
            },
            Some(None) => {
                tracing::error!(
                    layer = %layer_id,
                    conversion = %conversion.unwrap_or_default(),
                    known = ?UnitConversion::KNOWN_NAMES,
                    "Unknown unit conversion in layer config; values will be reported in native units"
                );
                Self {
                    display: native.clone(),
                    native,
                    conversion: UnitConversion::None,
                }
            }
        }
    }

    /// Create a UnitConfig by merging Zarr native units with layer config display preferences.
    ///
    /// This is the preferred way to create UnitConfig when rendering data, as it:
    /// 1. Uses native units from Zarr metadata (source of truth)
    /// 2. Uses display units from layer config (user preference)
    /// 3. Infers the appropriate conversion automatically
    ///
    /// # Arguments
    /// * `zarr_native` - Native units from Zarr metadata (e.g., "K", "Pa", "%")
    /// * `layer_config` - Optional layer config with display preferences
    ///
    /// # Fallback behavior
    /// - If `zarr_native` is empty/"unknown", falls back to layer config's native
    /// - If no layer config, uses zarr_native for both native and display (no conversion)
    pub fn from_zarr_and_config(zarr_native: &str, layer_config: Option<&UnitConfig>) -> Self {
        // Determine effective native units
        let native = if zarr_native.is_empty() || zarr_native == "unknown" {
            // Fall back to layer config's native if Zarr doesn't have it
            layer_config.map(|c| c.native.clone()).unwrap_or_default()
        } else {
            zarr_native.to_string()
        };

        // Determine display units and conversion
        let (display, conversion) = if let Some(config) = layer_config {
            if !config.display.is_empty() {
                // Layer config specifies display units
                // If config has explicit conversion, use it; otherwise infer
                let conv = if config.conversion != UnitConversion::None {
                    config.conversion.clone()
                } else {
                    UnitConversion::infer(&native, &config.display)
                };
                (config.display.clone(), conv)
            } else {
                // No display preference, use native as display
                (native.clone(), UnitConversion::None)
            }
        } else {
            // No layer config, use native as display
            (native.clone(), UnitConversion::None)
        };

        Self {
            native,
            display,
            conversion,
        }
    }

    /// Check if this config has meaningful unit information
    pub fn has_units(&self) -> bool {
        !self.native.is_empty() || !self.display.is_empty()
    }

    /// Get the display unit string, falling back to native if display is empty
    pub fn effective_display(&self) -> &str {
        if self.display.is_empty() {
            &self.native
        } else {
            &self.display
        }
    }
}

/// Level (elevation) configuration for a layer
#[derive(Debug, Clone)]
pub struct LevelConfig {
    /// Level value string (e.g., "2 m above ground", "500 mb")
    pub value: String,
    /// Whether this is the default level
    pub default: bool,
}

/// Layer configuration loaded from YAML
#[derive(Debug, Clone, Default)]
pub struct LayerConfig {
    /// Layer ID (e.g., "gfs_TMP")
    pub id: String,
    /// Parameter code (e.g., "TMP", "PRMSL")
    pub parameter: String,
    /// Human-readable title
    pub title: String,
    /// Description/abstract
    pub abstract_text: Option<String>,
    /// Path to style JSON file (relative to styles dir, e.g., "temperature.json")
    pub style_file: String,
    /// Unit configuration
    pub units: UnitConfig,
    /// Available levels/elevations
    pub levels: Vec<LevelConfig>,
    /// Whether this is a composite layer (e.g., wind barbs from UGRD+VGRD)
    pub composite: bool,
    /// Required parameters for composite layers
    pub requires: Vec<String>,
    /// Whether this is an accumulation parameter
    pub accumulation: bool,
    /// Default style per level (YAML `level_styles`): level value -> style
    /// name of `style_file`. A request without a style (`STYLES=` empty or
    /// `default`) for that level is drawn with it; levels not listed use the
    /// style file's default. See [`LayerConfig::effective_style`].
    pub level_styles: HashMap<String, String>,
    /// Unit of the ELEVATION dimension (YAML `elevation_units`, optional):
    /// overrides what [`derive_elevation_units`] reads from the level strings,
    /// e.g. `cm` for soil-depth levels. An empty string states "no unit".
    pub elevation_units: Option<String>,
}

/// Level strings compared the way requests spell them: `850 mb`, `850_mb`
/// and `850 MB` name one level.
fn same_level(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().replace('_', " ").to_ascii_lowercase();
    norm(a) == norm(b)
}

/// Unit of an ELEVATION dimension whose values are `levels`, derived from the
/// level strings: `hPa` when every level is a pressure level (`500 mb`,
/// `850 hPa`; 1 mb = 1 hPa), `m` when every level is a height (`2 m above
/// ground`, `100 m above MSL`), and empty when the levels are mixed or are
/// named surfaces (`surface`, `cloud base`, `0-10 cm depth`) - there is no one
/// unit to state then, and a wrong one is worse than none.
pub fn derive_elevation_units<S: AsRef<str>>(levels: &[S]) -> &'static str {
    fn unit_of(level: &str) -> Option<&'static str> {
        let (number, rest) = level.trim().split_once(' ')?;
        number.parse::<f64>().ok()?;
        let rest = rest.trim();
        if rest.eq_ignore_ascii_case("mb") || rest.eq_ignore_ascii_case("hPa") {
            Some("hPa")
        } else if rest == "m" || rest.starts_with("m above ") {
            Some("m")
        } else {
            None
        }
    }
    let mut units = levels.iter().map(|l| unit_of(l.as_ref()));
    match units.next() {
        Some(Some(first)) if units.all(|u| u == Some(first)) => first,
        _ => "",
    }
}

impl LayerConfig {
    /// `units` (and `unitSymbol`) of this layer's ELEVATION dimension when it
    /// advertises `levels`: the layer's `elevation_units` override if the
    /// config has one, else [`derive_elevation_units`].
    pub fn elevation_units_for<S: AsRef<str>>(&self, levels: &[S]) -> &str {
        match self.elevation_units.as_deref() {
            Some(units) => units.trim(),
            None => derive_elevation_units(levels),
        }
    }

    /// The style this layer is drawn with by default at `level` (`None`: the
    /// layer's default level), if the layer config names one (`level_styles`).
    /// `None` means "the default style of the style file".
    pub fn default_style_for_level(&self, level: Option<&str>) -> Option<&str> {
        if self.level_styles.is_empty() {
            return None;
        }
        let level = level
            .filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("default"))
            .or_else(|| self.default_level())?;
        self.level_styles
            .iter()
            .find(|(configured, _)| same_level(configured, level))
            .map(|(_, style)| style.as_str())
    }

    /// The layer's default style as advertised in capabilities: the one of the
    /// default level, when configured.
    pub fn default_style(&self) -> Option<&str> {
        self.default_style_for_level(None)
    }

    /// The style to draw with for a request that asked for `requested` at
    /// `level`. An explicit style is kept; an empty one or `default` becomes
    /// the level's configured default when there is one, and stays as it is
    /// otherwise (the renderers then take the style file's default).
    ///
    /// GetMap, GetTile, tile prefetch and cache warming all resolve the style
    /// through this, with the level they render.
    pub fn effective_style<'a>(&'a self, requested: &'a str, level: Option<&str>) -> &'a str {
        if requested.is_empty() || requested.eq_ignore_ascii_case("default") {
            self.default_style_for_level(level).unwrap_or(requested)
        } else {
            requested
        }
    }

    /// The levels whose configured default style is `style`, in the order the
    /// layer lists its levels.
    pub fn levels_with_default_style(&self, style: &str) -> Vec<&str> {
        self.levels
            .iter()
            .map(|l| l.value.as_str())
            .filter(|level| self.default_style_for_level(Some(level)) == Some(style))
            .collect()
    }

    /// The level a request without ELEVATION is answered with, as one of the
    /// levels the catalog holds (`available`): what capabilities must
    /// advertise as the ELEVATION default. `None` when the configured default
    /// level has no data (the caller then advertises a level that has).
    pub fn advertised_default_level<'a>(&self, available: &'a [String]) -> Option<&'a str> {
        let default = self.default_level()?;
        available
            .iter()
            .find(|level| same_level(level, default))
            .map(String::as_str)
    }

    /// Drop `level_styles` entries that cannot be honoured - a key that is not
    /// one of the layer's levels, or a style `style_names` (the styles of the
    /// layer's style file; `None` when the file could not be read) does not
    /// have - and return a description of each. A dropped level falls back to
    /// the style file's default instead of failing every default-style request
    /// with "style not found".
    pub fn prune_level_styles(&mut self, style_names: Option<&[String]>) -> Vec<String> {
        let mut problems = Vec::new();
        let levels = &self.levels;
        let (id, style_file) = (&self.id, &self.style_file);
        self.level_styles.retain(|level, style| {
            if !levels.iter().any(|l| same_level(&l.value, level)) {
                problems.push(format!(
                    "layer '{id}': level_styles key '{level}' is not one of the layer's levels"
                ));
                return false;
            }
            if style_names.is_some_and(|names| !names.iter().any(|n| n == style)) {
                problems.push(format!(
                    "layer '{id}': level_styles['{level}'] = '{style}' is not a style of {style_file}"
                ));
                return false;
            }
            true
        });
        problems.sort();
        problems
    }
}

/// Names of the styles in a style JSON file; `None` if it cannot be read.
fn style_names_in(path: &str) -> Option<Vec<String>> {
    let json: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    Some(json.get("styles")?.as_object()?.keys().cloned().collect())
}

impl LayerConfig {
    /// Get the default level for this layer
    pub fn default_level(&self) -> Option<&str> {
        self.levels
            .iter()
            .find(|l| l.default)
            .or_else(|| self.levels.first())
            .map(|l| l.value.as_str())
    }

    /// Get all level values as strings
    pub fn level_values(&self) -> Vec<String> {
        self.levels.iter().map(|l| l.value.clone()).collect()
    }
}

/// Model layer configuration - contains all layers for a weather model
#[derive(Debug, Clone)]
pub struct ModelLayerConfig {
    /// Model ID (e.g., "gfs", "hrrr")
    pub model: String,
    /// Display name (e.g., "GFS - Global Forecast System")
    pub display_name: String,
    /// Default bounding box
    pub default_bbox: Option<BoundingBoxConfig>,
    /// Layers for this model
    pub layers: Vec<LayerConfig>,
}

impl ModelLayerConfig {
    /// Find a layer by parameter code (case-insensitive)
    pub fn get_layer_by_parameter(&self, parameter: &str) -> Option<&LayerConfig> {
        self.layers
            .iter()
            .find(|l| l.parameter.eq_ignore_ascii_case(parameter))
    }

    /// Find a layer by layer ID (case-insensitive)
    pub fn get_layer_by_id(&self, id: &str) -> Option<&LayerConfig> {
        self.layers.iter().find(|l| l.id.eq_ignore_ascii_case(id))
    }
}

/// Bounding box configuration
#[derive(Debug, Clone)]
pub struct BoundingBoxConfig {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl Default for BoundingBoxConfig {
    fn default() -> Self {
        Self {
            west: -180.0,
            south: -90.0,
            east: 180.0,
            north: 90.0,
        }
    }
}

// ============================================================================
// YAML Parsing Structures
// ============================================================================

#[derive(Debug, Deserialize)]
struct YamlLayerFile {
    model: String,
    display_name: String,
    #[serde(default)]
    default_bbox: Option<YamlBoundingBox>,
    layers: Vec<YamlLayer>,
}

#[derive(Debug, Deserialize)]
struct YamlBoundingBox {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

#[derive(Debug, Deserialize)]
struct YamlLayer {
    id: String,
    parameter: String,
    title: String,
    #[serde(rename = "abstract")]
    abstract_text: Option<String>,
    style_file: String,
    #[serde(default)]
    units: Option<YamlUnits>,
    #[serde(default)]
    levels: Vec<YamlLevel>,
    #[serde(default)]
    composite: bool,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    accumulation: bool,
    #[serde(default)]
    level_styles: HashMap<String, String>,
    #[serde(default)]
    elevation_units: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct YamlUnits {
    native: Option<String>,
    display: Option<String>,
    conversion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YamlLevel {
    value: String,
    #[serde(default)]
    default: bool,
}

// ============================================================================
// Registry
// ============================================================================

/// Registry of layer configurations for all models.
#[derive(Debug, Clone, Default)]
pub struct LayerConfigRegistry {
    /// Configs keyed by model ID
    configs: HashMap<String, ModelLayerConfig>,
    /// Style config directory path
    style_dir: String,
    /// Revision of each model's loaded layer file (see [`Self::config_revision`])
    revisions: HashMap<String, String>,
}

impl LayerConfigRegistry {
    /// Create a new empty registry
    pub fn new() -> Self {
        Self {
            configs: HashMap::new(),
            revisions: HashMap::new(),
            style_dir: "./config/styles".to_string(),
        }
    }

    /// Load layer configurations from a directory (e.g., config/layers/)
    pub fn load_from_directory<P: AsRef<Path>>(config_dir: P) -> Self {
        let mut registry = Self::new();
        registry.reload_from_directory(config_dir);
        registry
    }

    /// Reload layer configurations from a directory (hot reload support)
    /// Returns the number of models loaded and total layers
    pub fn reload_from_directory<P: AsRef<Path>>(&mut self, config_dir: P) -> (usize, usize) {
        let layers_dir = config_dir.as_ref().join("layers");

        // Set style directory relative to config dir
        self.style_dir = config_dir
            .as_ref()
            .join("styles")
            .to_string_lossy()
            .to_string();

        // Clear existing configs before reload
        self.configs.clear();
        self.revisions.clear();

        if !layers_dir.exists() {
            warn!(path = ?layers_dir, "Layers config directory not found");
            return (0, 0);
        }

        let entries = match fs::read_dir(&layers_dir) {
            Ok(entries) => entries,
            Err(e) => {
                warn!(error = %e, path = ?layers_dir, "Failed to read layers directory");
                return (0, 0);
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("yaml") {
                if let Some((mut config, revision)) = Self::load_layer_file(&path) {
                    // Per-level default styles must name levels and styles that exist
                    for layer in &mut config.layers {
                        if layer.level_styles.is_empty() {
                            continue;
                        }
                        let names =
                            style_names_in(&format!("{}/{}", self.style_dir, layer.style_file));
                        for problem in layer.prune_level_styles(names.as_deref()) {
                            tracing::error!(problem = %problem, "Ignoring level_styles entry");
                        }
                    }
                    info!(
                        model = %config.model,
                        layers = config.layers.len(),
                        revision = %revision,
                        "Loaded layer config"
                    );
                    self.revisions.insert(config.model.clone(), revision);
                    self.configs.insert(config.model.clone(), config);
                }
            }
        }

        let models = self.configs.len();
        let layers = self.total_layers();

        info!(
            models = models,
            total_layers = layers,
            "Layer config registry loaded"
        );

        (models, layers)
    }

    /// Load a single layer config file
    fn load_layer_file<P: AsRef<Path>>(path: P) -> Option<(ModelLayerConfig, String)> {
        let contents = match fs::read_to_string(path.as_ref()) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, path = ?path.as_ref(), "Failed to read layer file");
                return None;
            }
        };
        let revision = Self::revision_of(&contents);

        let yaml: YamlLayerFile = match serde_yaml::from_str(&contents) {
            Ok(y) => y,
            Err(e) => {
                warn!(error = %e, path = ?path.as_ref(), "Failed to parse layer file");
                return None;
            }
        };

        let layers = yaml
            .layers
            .into_iter()
            .map(|l| LayerConfig {
                units: l
                    .units
                    .map(|u| UnitConfig::from_yaml_fields(&l.id, u.native, u.display, u.conversion))
                    .unwrap_or_default(),
                id: l.id,
                parameter: l.parameter,
                title: l.title,
                abstract_text: l.abstract_text,
                style_file: l.style_file,
                levels: l
                    .levels
                    .into_iter()
                    .map(|lv| LevelConfig {
                        value: lv.value,
                        default: lv.default,
                    })
                    .collect(),
                composite: l.composite,
                requires: l.requires,
                accumulation: l.accumulation,
                level_styles: l.level_styles,
                elevation_units: l.elevation_units,
            })
            .collect();

        Some((
            ModelLayerConfig {
                model: yaml.model,
                display_name: yaml.display_name,
                default_bbox: yaml.default_bbox.map(|b| BoundingBoxConfig {
                    west: b.west,
                    south: b.south,
                    east: b.east,
                    north: b.north,
                }),
                layers,
            },
            revision,
        ))
    }

    /// Revision of a layer file with these contents: `c` + 8 hex digits of a
    /// hash that is the same in every process and build (the Redis tile cache
    /// is shared between pods, which `std`'s hasher does not allow for).
    pub fn revision_of(contents: &str) -> String {
        // FNV-1a, 64 bit, folded to 32
        let hash = contents
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        format!("c{:08x}", (hash >> 32) as u32 ^ hash as u32)
    }

    /// Revision of the layer configuration `model` was loaded from: a short
    /// hash of its `config/layers/<model>.yaml` as loaded (or reloaded). Empty
    /// for a model without a layer file.
    ///
    /// It is part of every tile cache key (`tile_version::tile_cache_keys`),
    /// next to the style file's revision. A layer file decides pixels too -
    /// unit conversion, default level, which style file, accumulation,
    /// composites - and an edit of it used to leave Redis serving tiles drawn
    /// under the old configuration for the whole TTL (WX-057).
    pub fn config_revision(&self, model: &str) -> &str {
        self.revisions.get(model).map(String::as_str).unwrap_or("")
    }

    /// Get total number of layers across all models
    pub fn total_layers(&self) -> usize {
        self.configs.values().map(|c| c.layers.len()).sum()
    }

    /// Get layer config for a specific model
    pub fn get_model(&self, model: &str) -> Option<&ModelLayerConfig> {
        self.configs.get(model)
    }

    /// Get all model IDs
    pub fn models(&self) -> Vec<&str> {
        self.configs.keys().map(|s| s.as_str()).collect()
    }

    /// Get layer config by layer ID (e.g., "gfs_TMP")
    pub fn get_layer(&self, layer_id: &str) -> Option<&LayerConfig> {
        // Parse layer_id format: "model_parameter"
        let parts: Vec<&str> = layer_id.splitn(2, '_').collect();
        if parts.len() < 2 {
            return None;
        }

        let model = parts[0];
        self.configs
            .get(model)
            .and_then(|m| m.get_layer_by_id(layer_id))
    }

    /// Get layer config by model and parameter
    pub fn get_layer_by_param(&self, model: &str, parameter: &str) -> Option<&LayerConfig> {
        self.configs
            .get(model)
            .and_then(|m| m.get_layer_by_parameter(parameter))
    }

    /// Get the full path to a style file for a layer
    pub fn get_style_path(&self, layer: &LayerConfig) -> String {
        format!("{}/{}", self.style_dir, layer.style_file)
    }

    /// Get style file path for a model/parameter combination.
    /// Returns None if no layer config is found.
    pub fn try_get_style_file(&self, model: &str, parameter: &str) -> Option<String> {
        self.get_layer_by_param(model, parameter)
            .map(|layer| format!("{}/{}", self.style_dir, layer.style_file))
    }

    /// Style file path for a model/parameter combination; `None` when the
    /// layer is not configured.
    ///
    /// This used to panic for an unconfigured layer. The model and parameter
    /// come straight from the request (`LAYERS=mrms_WIND_BARBS`), so that was a
    /// request-triggered panic; every caller now answers with an exception.
    /// Same as [`Self::try_get_style_file`], kept under the name callers know.
    pub fn get_style_file_for_parameter(&self, model: &str, parameter: &str) -> Option<String> {
        self.try_get_style_file(model, parameter)
    }

    /// Check if a model has layer configs loaded
    pub fn has_model(&self, model: &str) -> bool {
        self.configs.contains_key(model)
    }

    /// Check if a specific model/parameter combination has a layer config
    pub fn has_layer(&self, model: &str, parameter: &str) -> bool {
        self.get_layer_by_param(model, parameter).is_some()
    }

    /// Try to get display name for a model. Returns None if not found.
    pub fn try_get_model_display_name(&self, model: &str) -> Option<String> {
        self.configs.get(model).map(|c| c.display_name.clone())
    }

    /// Get display name for a model.
    ///
    /// # Panics
    /// Panics if no model config is found.
    pub fn get_model_display_name(&self, model: &str) -> String {
        self.try_get_model_display_name(model).unwrap_or_else(|| {
            panic!(
                "No layer config found for model='{}'. \
                 Add config/layers/{}.yaml with model configuration.",
                model, model
            )
        })
    }

    /// Try to get display name for a parameter. Returns None if not found.
    pub fn try_get_parameter_display_name(&self, model: &str, parameter: &str) -> Option<String> {
        self.get_layer_by_param(model, parameter)
            .map(|l| l.title.clone())
    }

    /// Get display name for a parameter.
    ///
    /// # Panics
    /// Panics if no layer config is found for the model/parameter combination.
    pub fn get_parameter_display_name(&self, model: &str, parameter: &str) -> String {
        self.try_get_parameter_display_name(model, parameter)
            .unwrap_or_else(|| {
                panic!(
                    "No layer config found for model='{}', parameter='{}'. \
                 Add this layer to config/layers/{}.yaml.",
                    model, parameter, model
                )
            })
    }

    /// Validate that all parameters in the catalog have layer configs.
    /// Returns a list of (model, parameter) tuples that are missing configs.
    pub fn find_missing_configs(
        &self,
        models: &[String],
        model_params: &std::collections::HashMap<String, Vec<String>>,
    ) -> Vec<(String, String)> {
        let mut missing = Vec::new();

        for model in models {
            if let Some(params) = model_params.get(model) {
                for param in params {
                    // Skip WIND_BARBS as it's a synthetic layer
                    if param == "WIND_BARBS" {
                        continue;
                    }
                    if !self.has_layer(model, param) {
                        missing.push((model.clone(), param.clone()));
                    }
                }
            }
        }

        missing
    }

    /// Validate that all parameters in the catalog have layer configs.
    /// Returns Ok(()) if all configs are present, or Err with a descriptive message.
    pub fn validate_catalog_coverage(
        &self,
        models: &[String],
        model_params: &std::collections::HashMap<String, Vec<String>>,
    ) -> Result<(), String> {
        let missing = self.find_missing_configs(models, model_params);

        if missing.is_empty() {
            return Ok(());
        }

        // Group by model for better error messages
        let mut by_model: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (model, param) in missing {
            by_model.entry(model).or_default().push(param);
        }

        let mut error_parts = Vec::new();
        for (model, params) in by_model {
            error_parts.push(format!(
                "  - {}: {} (add to config/layers/{}.yaml)",
                model,
                params.join(", "),
                model
            ));
        }

        Err(format!(
            "Missing layer configurations for the following parameters:\n{}\n\n\
             Each parameter in the catalog must have a layer config that specifies:\n\
             - style_file: Which JSON style file to use\n\
             - title: Human-readable name\n\
             - units: Native and display units with optional conversion",
            error_parts.join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    /// WX-057: every model's layer file has a revision that follows the file's
    /// contents and is recomputed by a reload.
    #[test]
    fn a_layer_file_edit_changes_that_models_config_revision() {
        let dir = std::env::temp_dir().join(format!("wx057-layers-{}", std::process::id()));
        let layers = dir.join("layers");
        std::fs::create_dir_all(&layers).unwrap();
        let file = |units: &str| {
            format!(
                "model: {{m}}\ndisplay_name: M\nlayers:\n  - id: {{m}}_TMP\n    parameter: TMP\n    title: T\n    style_file: temperature.json\n    units:\n      native: K\n      display: {units}\n"
            )
        };
        let write = |model: &str, units: &str| {
            std::fs::write(
                layers.join(format!("{model}.yaml")),
                file(units).replace("{m}", model),
            )
            .unwrap()
        };
        write("aaa", "K");
        write("bbb", "K");
        let mut registry = super::LayerConfigRegistry::load_from_directory(&dir);
        if !registry.has_model("aaa") {
            // the minimal file above no longer satisfies the schema: the
            // property is then covered by `revision_of` below alone
            let _ = std::fs::remove_dir_all(&dir);
            panic!("test layer file did not load");
        }
        let (a, b) = (
            registry.config_revision("aaa").to_string(),
            registry.config_revision("bbb").to_string(),
        );
        assert!(a.starts_with('c') && a.len() == 9, "{a}");
        assert_ne!(a, b, "the model name is part of the file");
        assert_eq!(registry.config_revision("nosuchmodel"), "");

        // unchanged files: same revision after a reload (other pods agree)
        registry.reload_from_directory(&dir);
        assert_eq!(registry.config_revision("aaa"), a);

        // one file edited: that model's revision changes, the other's does not
        write("aaa", "C");
        registry.reload_from_directory(&dir);
        assert_ne!(registry.config_revision("aaa"), a);
        assert_eq!(registry.config_revision("bbb"), b);

        assert_eq!(
            super::LayerConfigRegistry::revision_of("x"),
            super::LayerConfigRegistry::revision_of("x")
        );
        assert_ne!(
            super::LayerConfigRegistry::revision_of("x"),
            super::LayerConfigRegistry::revision_of("y")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    // ------------------------------------------------------------------
    // WX-038 / F-CFG-03: every conversion name used in config is implemented
    // ------------------------------------------------------------------

    fn config_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
    }

    #[test]
    fn metre_and_fraction_conversions_convert() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-6 * b.abs().max(1.0);
        // the ticket's examples: a 1500 m ceiling is 4921 ft; 0.05 m of snow is 1.97 in
        let ft = UnitConversion::try_from_name("m_to_ft").unwrap();
        assert!(
            close(ft.apply(1500.0), 4921.259842519685),
            "{}",
            ft.apply(1500.0)
        );
        let inch = UnitConversion::try_from_name("m_to_in").unwrap();
        assert!(
            close(inch.apply(0.05), 1.968503937007874),
            "{}",
            inch.apply(0.05)
        );
        assert!(close(UnitConversion::MToKft.apply(3048.0), 10.0));
        assert!(close(
            UnitConversion::MsToKt.apply(10.0),
            19.438444924406047
        ));
        assert!(close(UnitConversion::FractionToPercent.apply(0.8), 80.0));
        assert_eq!(
            UnitConversion::try_from_name("Pa_to_mb"),
            Some(UnitConversion::PaToHPa)
        );
        assert_eq!(UnitConversion::MToFt.display_symbol(), "ft");
        assert_eq!(UnitConversion::MToIn.display_symbol(), "in");
        // inferred when the YAML names no conversion
        assert_eq!(UnitConversion::infer("m", "ft"), UnitConversion::MToFt);
        assert_eq!(UnitConversion::infer("m", "in"), UnitConversion::MToIn);
        assert_eq!(UnitConversion::infer("m/s", "kt"), UnitConversion::MsToKt);
        assert_eq!(
            UnitConversion::infer("fraction", "%"),
            UnitConversion::FractionToPercent
        );
        // "%" data shown as "%" is not multiplied
        assert_eq!(UnitConversion::infer("%", "%"), UnitConversion::None);
    }

    #[test]
    fn known_names_all_parse_and_unknown_names_do_not() {
        for name in UnitConversion::KNOWN_NAMES {
            assert!(UnitConversion::try_from_name(name).is_some(), "{name}");
        }
        for name in ["m_to_furlongs", "", "K_TO_C", "m_to_ft "] {
            assert_eq!(UnitConversion::try_from_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn unknown_conversion_never_keeps_a_display_unit_it_cannot_reach() {
        let u = UnitConfig::from_yaml_fields(
            "x_CEIL",
            Some("m".into()),
            Some("furlongs".into()),
            Some("m_to_furlongs".into()),
        );
        assert_eq!(u.conversion, UnitConversion::None);
        assert_eq!(
            u.effective_display(),
            "m",
            "an unconvertible value must be labelled with its native unit"
        );
        // a known conversion keeps the configured display unit
        let u = UnitConfig::from_yaml_fields(
            "x_CEIL",
            Some("m".into()),
            Some("ft".into()),
            Some("m_to_ft".into()),
        );
        assert_eq!(
            (u.conversion.clone(), u.effective_display()),
            (UnitConversion::MToFt, "ft")
        );
        // end to end with Zarr native units, as GetFeatureInfo builds it
        let merged = UnitConfig::from_zarr_and_config("m", Some(&u));
        assert_eq!(merged.conversion, UnitConversion::MToFt);
        assert_eq!(merged.effective_display(), "ft");
    }

    /// Every `conversion:` in the shipped layer files is implemented, and the layers
    /// the ticket names really convert.
    #[test]
    fn shipped_layer_files_use_only_implemented_conversions() {
        let mut seen = 0;
        for entry in fs::read_dir(config_root().join("layers")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            for line in fs::read_to_string(&path).unwrap().lines() {
                let line = line.trim();
                if let Some(name) = line.strip_prefix("conversion:") {
                    let name = name.split('#').next().unwrap().trim().trim_matches('"');
                    seen += 1;
                    assert!(
                        UnitConversion::try_from_name(name).is_some(),
                        "{}: conversion '{}' is not implemented",
                        path.display(),
                        name
                    );
                }
            }
        }
        assert!(
            seen > 20,
            "premise: layer files declare conversions ({seen})"
        );

        let registry = LayerConfigRegistry::load_from_directory(config_root());
        for (parameter, want) in [
            ("CEIL", UnitConversion::MToFt),
            ("ASNOW06", UnitConversion::MToIn),
        ] {
            let layer = registry
                .get_layer_by_param("nbm-conus", parameter)
                .unwrap_or_else(|| panic!("nbm-conus {parameter} not configured"));
            assert_eq!(layer.units.conversion, want, "{parameter}");
        }
    }

    /// The config validator must not accept a conversion name the server ignores.
    #[test]
    fn validator_conversion_list_is_a_subset_of_the_implemented_names() {
        let py = fs::read_to_string(config_root().join("models/validate.py")).unwrap();
        let start = py.find("VALID_CONVERSIONS = {").expect("VALID_CONVERSIONS");
        let body = &py[start..start + py[start..].find('}').unwrap()];
        let names: Vec<&str> = body.split('"').skip(1).step_by(2).collect();
        assert!(names.contains(&"m_to_ft"), "premise: parsed {names:?}");
        for name in names {
            assert!(
                UnitConversion::KNOWN_NAMES.contains(&name),
                "validate.py accepts conversion '{name}' but wms-api does not implement it"
            );
        }
    }

    #[test]
    fn test_unit_conversion() {
        // Use epsilon comparison for floating point
        let eps = 1e-9;
        assert!((UnitConversion::KToC.apply(273.15) - 0.0).abs() < eps);
        assert!((UnitConversion::KToC.apply(300.0) - 26.85).abs() < eps);
        assert!((UnitConversion::PaToHPa.apply(101325.0) - 1013.25).abs() < eps);
        assert!((UnitConversion::MToKm.apply(1000.0) - 1.0).abs() < eps);
        assert!((UnitConversion::None.apply(42.0) - 42.0).abs() < eps);
    }

    #[test]
    fn test_unit_conversion_from_str() {
        assert_eq!(UnitConversion::from_str("K_to_C"), UnitConversion::KToC);
        assert_eq!(
            UnitConversion::from_str("Pa_to_hPa"),
            UnitConversion::PaToHPa
        );
        assert_eq!(UnitConversion::from_str("m_to_km"), UnitConversion::MToKm);
        assert_eq!(UnitConversion::from_str("unknown"), UnitConversion::None);
    }

    #[test]
    fn test_layer_default_level() {
        let layer = LayerConfig {
            id: "test".to_string(),
            parameter: "TMP".to_string(),
            title: "Temperature".to_string(),
            abstract_text: None,
            style_file: "temperature.json".to_string(),
            units: UnitConfig::default(),
            levels: vec![
                LevelConfig {
                    value: "1000 mb".to_string(),
                    default: false,
                },
                LevelConfig {
                    value: "2 m above ground".to_string(),
                    default: true,
                },
                LevelConfig {
                    value: "500 mb".to_string(),
                    default: false,
                },
            ],
            composite: false,
            requires: vec![],
            accumulation: false,
            ..Default::default()
        };

        assert_eq!(layer.default_level(), Some("2 m above ground"));
    }

    #[test]
    fn test_empty_registry() {
        let registry = LayerConfigRegistry::new();
        assert_eq!(registry.total_layers(), 0);
        assert!(registry.get_model("gfs").is_none());
    }

    #[test]
    fn test_unit_conversion_infer() {
        // Temperature conversions
        assert_eq!(UnitConversion::infer("K", "°C"), UnitConversion::KToC);
        assert_eq!(UnitConversion::infer("K", "C"), UnitConversion::KToC);
        assert_eq!(UnitConversion::infer("k", "c"), UnitConversion::KToC); // case insensitive
        assert_eq!(UnitConversion::infer("K", "°F"), UnitConversion::KToF);
        assert_eq!(UnitConversion::infer("K", "F"), UnitConversion::KToF);

        // Pressure conversions
        assert_eq!(UnitConversion::infer("Pa", "hPa"), UnitConversion::PaToHPa);
        assert_eq!(UnitConversion::infer("pa", "HPA"), UnitConversion::PaToHPa);
        assert_eq!(UnitConversion::infer("Pa", "mb"), UnitConversion::PaToHPa);

        // Distance conversions
        assert_eq!(UnitConversion::infer("m", "km"), UnitConversion::MToKm);

        // Speed conversions
        assert_eq!(UnitConversion::infer("m/s", "mph"), UnitConversion::MsToMph);

        // Same units - no conversion
        assert_eq!(UnitConversion::infer("m/s", "m/s"), UnitConversion::None);
        assert_eq!(UnitConversion::infer("%", "%"), UnitConversion::None);

        // Unknown combination - no conversion
        assert_eq!(UnitConversion::infer("foo", "bar"), UnitConversion::None);
    }

    #[test]
    fn test_unit_config_from_zarr_and_config() {
        // Case 1: Zarr has native units, layer config has display preference
        let layer_unit_config = UnitConfig {
            native: "K".to_string(),
            display: "°C".to_string(),
            conversion: UnitConversion::None, // Will be inferred
        };

        let result = UnitConfig::from_zarr_and_config("K", Some(&layer_unit_config));
        assert_eq!(result.native, "K");
        assert_eq!(result.display, "°C");
        assert_eq!(result.conversion, UnitConversion::KToC);

        // Case 2: Zarr has "unknown" - falls back to layer config
        let result = UnitConfig::from_zarr_and_config("unknown", Some(&layer_unit_config));
        assert_eq!(result.native, "K");
        assert_eq!(result.display, "°C");

        // Case 3: No layer config - uses Zarr native for both
        let result = UnitConfig::from_zarr_and_config("Pa", None);
        assert_eq!(result.native, "Pa");
        assert_eq!(result.display, "Pa");
        assert_eq!(result.conversion, UnitConversion::None);

        // Case 4: Layer config has explicit conversion
        let layer_with_conversion = UnitConfig {
            native: "K".to_string(),
            display: "°C".to_string(),
            conversion: UnitConversion::KToC,
        };
        let result = UnitConfig::from_zarr_and_config("K", Some(&layer_with_conversion));
        assert_eq!(result.conversion, UnitConversion::KToC);

        // Case 5: Percentage - no conversion needed
        let pct_config = UnitConfig {
            native: "%".to_string(),
            display: "%".to_string(),
            conversion: UnitConversion::None,
        };
        let result = UnitConfig::from_zarr_and_config("%", Some(&pct_config));
        assert_eq!(result.native, "%");
        assert_eq!(result.display, "%");
        assert_eq!(result.conversion, UnitConversion::None);
    }

    #[test]
    fn test_unit_config_effective_display() {
        // Has display
        let config = UnitConfig {
            native: "K".to_string(),
            display: "°C".to_string(),
            conversion: UnitConversion::KToC,
        };
        assert_eq!(config.effective_display(), "°C");

        // No display - uses native
        let config_no_display = UnitConfig {
            native: "m/s".to_string(),
            display: String::new(),
            conversion: UnitConversion::None,
        };
        assert_eq!(config_no_display.effective_display(), "m/s");
    }

    #[test]
    fn test_unit_conversion_display_symbol() {
        assert_eq!(UnitConversion::KToC.display_symbol(), "°C");
        assert_eq!(UnitConversion::KToF.display_symbol(), "°F");
        assert_eq!(UnitConversion::PaToHPa.display_symbol(), "hPa");
        assert_eq!(UnitConversion::MToKm.display_symbol(), "km");
        assert_eq!(UnitConversion::MsToMph.display_symbol(), "mph");
        assert_eq!(UnitConversion::None.display_symbol(), "");
    }

    #[test]
    fn test_unit_conversion_fahrenheit() {
        let eps = 0.1;
        // 273.15 K = 32°F (freezing point)
        assert!((UnitConversion::KToF.apply(273.15) - 32.0).abs() < eps);
        // 373.15 K = 212°F (boiling point)
        assert!((UnitConversion::KToF.apply(373.15) - 212.0).abs() < eps);
        // 300 K ≈ 80°F
        assert!((UnitConversion::KToF.apply(300.0) - 80.33).abs() < eps);
    }

    #[test]
    fn test_unit_conversion_speed() {
        let eps = 0.01;
        // 10 m/s ≈ 22.37 mph
        assert!((UnitConversion::MsToMph.apply(10.0) - 22.3694).abs() < eps);
        // 0 m/s = 0 mph
        assert!((UnitConversion::MsToMph.apply(0.0) - 0.0).abs() < eps);
    }

    #[test]
    fn test_unit_config_default() {
        let config = UnitConfig::default();
        assert!(config.native.is_empty());
        assert!(config.display.is_empty());
        assert_eq!(config.conversion, UnitConversion::None);
    }

    #[test]
    fn test_unit_config_has_units() {
        // Both native and display
        let config = UnitConfig {
            native: "K".to_string(),
            display: "°C".to_string(),
            conversion: UnitConversion::KToC,
        };
        assert!(config.has_units());

        // Only native
        let config_native_only = UnitConfig {
            native: "Pa".to_string(),
            display: String::new(),
            conversion: UnitConversion::None,
        };
        assert!(config_native_only.has_units());

        // Empty - no units
        let empty_config = UnitConfig::default();
        assert!(!empty_config.has_units());
    }

    #[test]
    fn test_layer_config_level_values() {
        let layer = LayerConfig {
            id: "test".to_string(),
            parameter: "TMP".to_string(),
            title: "Temperature".to_string(),
            abstract_text: None,
            style_file: "temperature.json".to_string(),
            units: UnitConfig::default(),
            levels: vec![
                LevelConfig {
                    value: "surface".to_string(),
                    default: true,
                },
                LevelConfig {
                    value: "850 mb".to_string(),
                    default: false,
                },
                LevelConfig {
                    value: "500 mb".to_string(),
                    default: false,
                },
            ],
            composite: false,
            requires: vec![],
            accumulation: false,
            ..Default::default()
        };

        let values = layer.level_values();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0], "surface");
        assert_eq!(values[1], "850 mb");
        assert_eq!(values[2], "500 mb");
    }

    #[test]
    fn test_layer_config_no_default_level() {
        let layer = LayerConfig {
            id: "test".to_string(),
            parameter: "TMP".to_string(),
            title: "Temperature".to_string(),
            abstract_text: None,
            style_file: "temperature.json".to_string(),
            units: UnitConfig::default(),
            levels: vec![LevelConfig {
                value: "surface".to_string(),
                default: false,
            }],
            composite: false,
            requires: vec![],
            accumulation: false,
            ..Default::default()
        };

        // No default - returns first level
        assert_eq!(layer.default_level(), Some("surface"));
    }

    #[test]
    fn test_layer_config_empty_levels() {
        let layer = LayerConfig {
            id: "test".to_string(),
            parameter: "TMP".to_string(),
            title: "Temperature".to_string(),
            abstract_text: None,
            style_file: "temperature.json".to_string(),
            units: UnitConfig::default(),
            levels: vec![],
            composite: false,
            requires: vec![],
            accumulation: false,
            ..Default::default()
        };

        assert!(layer.default_level().is_none());
        assert!(layer.level_values().is_empty());
    }
    // ------------------------------------------------------------------
    // MRMS radar / QPE split (config/layers/mrms.yaml, mrms-qpe.yaml)
    // ------------------------------------------------------------------

    fn real_layers() -> LayerConfigRegistry {
        LayerConfigRegistry::load_from_directory(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
        )
    }

    #[test]
    fn qpe_layers_are_named_for_the_mrms_qpe_model() {
        let r = real_layers();
        for (id, param) in [
            ("mrms-qpe_QPE_01H", "QPE_01H"),
            ("mrms-qpe_QPE_24H", "QPE_24H"),
        ] {
            let layer = r.get_layer(id).unwrap_or_else(|| panic!("{id} missing"));
            assert_eq!(layer.parameter, param);
            assert!(layer.accumulation, "{id} is an accumulation");
            assert_eq!(
                r.get_layer_by_param("mrms-qpe", param)
                    .map(|l| l.id.as_str()),
                Some(id)
            );
        }
    }

    #[test]
    fn the_old_mrms_qpe_layer_names_are_gone_and_radar_layers_remain() {
        let r = real_layers();
        // GetMap resolves `{model}_{param}` through the model's own config, so the old names
        // fail cleanly instead of resolving to a model that no longer ingests them.
        assert!(r.get_layer("mrms_QPE_01H").is_none());
        assert!(r.get_layer("mrms_QPE_24H").is_none());
        assert!(r.get_layer("mrms_REFL").is_some());
        assert!(r.get_layer("mrms_PRECIP_RATE").is_some());
        assert!(r.get_layer_by_param("mrms", "QPE_01H").is_none());
    }

    #[test]
    fn mrms_qpe_is_an_observation_model_so_it_gets_a_time_dimension() {
        let models = crate::model_config::ModelDimensionRegistry::load_from_directory(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
        );
        assert!(models.is_observation("mrms-qpe"));
        assert!(models.is_observation("mrms"));
    }

    #[test]
    fn the_hrrr_sea_level_pressure_layer_is_named_for_the_parameter_hrrr_publishes() {
        let r = real_layers();
        let layer = r.get_layer("hrrr_MSLMA").expect("hrrr_MSLMA");
        assert_eq!(layer.parameter, "MSLMA");
        // hrrr_PRMSL never had data (HRRR has no PRMSL) and was renamed, not kept as a dead twin
        assert!(r.get_layer("hrrr_PRMSL").is_none());
        assert!(r.get_layer_by_param("hrrr", "PRMSL").is_none());
    }

    // ------------------------------------------------------------------
    // ELEVATION dimension units (WX-041)
    // ------------------------------------------------------------------

    #[test]
    fn elevation_units_come_from_the_level_strings_or_the_layer_override() {
        // pressure levels, either spelling
        assert_eq!(
            derive_elevation_units(&["1000 mb", "500 mb", "10 mb"]),
            "hPa"
        );
        assert_eq!(derive_elevation_units(&["850 hPa", "500 mb"]), "hPa");
        // heights, above ground or above mean sea level
        assert_eq!(
            derive_elevation_units(&["2 m above ground", "10 m above ground"]),
            "m"
        );
        assert_eq!(derive_elevation_units(&["100 m above MSL"]), "m");
        // mixed, named surfaces, other quantities, nothing: no unit
        assert_eq!(derive_elevation_units(&["2 m above ground", "500 mb"]), "");
        assert_eq!(derive_elevation_units(&["surface", "500 mb"]), "");
        assert_eq!(derive_elevation_units(&["surface", "cloud base"]), "");
        assert_eq!(
            derive_elevation_units(&["0-10 cm depth", "10-40 cm depth"]),
            ""
        );
        assert_eq!(derive_elevation_units(&["10 cm depth"]), "");
        assert_eq!(derive_elevation_units(&["mb", "x mb"]), "");
        assert_eq!(derive_elevation_units::<&str>(&[]), "");

        // the layer's own levels, and the override key
        let r = real_layers();
        let hgt = r.get_layer("gfs_HGT").expect("gfs_HGT");
        assert_eq!(hgt.elevation_units, None);
        assert_eq!(hgt.elevation_units_for(&hgt.level_values()), "hPa");
        let mut soil = LayerConfig {
            elevation_units: Some("cm".to_string()),
            ..Default::default()
        };
        assert_eq!(
            soil.elevation_units_for(&["10 cm depth", "40 cm depth"]),
            "cm"
        );
        // an explicit empty override silences a derived unit
        soil.elevation_units = Some(String::new());
        assert_eq!(soil.elevation_units_for(&["500 mb", "850 mb"]), "");

        // the key is read from YAML
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("layers")).unwrap();
        std::fs::write(
            dir.path().join("layers/x.yaml"),
            "model: x\ndisplay_name: X\nlayers:\n  - id: x_SOILW\n    parameter: SOILW\n    title: Soil\n    style_file: soil_moisture.json\n    elevation_units: cm\n    levels:\n      - value: \"10 cm depth\"\n      - value: \"40 cm depth\"\n",
        )
        .unwrap();
        let loaded = LayerConfigRegistry::load_from_directory(dir.path());
        let layer = loaded.get_layer("x_SOILW").expect("x_SOILW");
        assert_eq!(layer.elevation_units.as_deref(), Some("cm"));
        assert_eq!(layer.elevation_units_for(&layer.level_values()), "cm");
    }

    // ------------------------------------------------------------------
    // Per-level default styles (WX-013)
    // ------------------------------------------------------------------

    fn style_json(file: &str) -> serde_json::Value {
        let path = config_root().join("styles").join(file);
        serde_json::from_str(&std::fs::read_to_string(&path).expect("style file")).expect("json")
    }

    /// (level, ICAO standard-atmosphere height of that pressure surface in dkm)
    const STANDARD_HEIGHTS_DKM: &[(&str, f64)] = &[
        ("1000 mb", 11.1),
        ("925 mb", 76.2),
        ("850 mb", 145.7),
        ("700 mb", 301.2),
        ("500 mb", 557.4),
        ("300 mb", 916.4),
        ("250 mb", 1036.3),
        ("200 mb", 1178.4),
        ("100 mb", 1618.0),
        ("70 mb", 1844.2),
        ("50 mb", 2057.6),
        ("30 mb", 2384.9),
        ("20 mb", 2648.1),
        ("10 mb", 3105.5),
    ];

    /// gfs_HGT had one 480-600 dkm ramp for every pressure level, so only the
    /// 500 mb surface had any contrast. Every configured level now resolves to
    /// a default style whose range holds that surface (and not its neighbours').
    #[test]
    fn every_gfs_hgt_level_has_a_default_style_whose_range_fits_that_surface() {
        let r = real_layers();
        let hgt = r.get_layer("gfs_HGT").expect("gfs_HGT");
        assert_eq!(hgt.style_file, "geopotential.json");
        let styles = style_json("geopotential.json");
        let range_of = |style: &str| {
            let s = &styles["styles"][style];
            assert_eq!(s["type"], "gradient", "{style}");
            assert_eq!(s["transform"]["scale"], 0.1, "{style}: gpm -> dkm");
            (
                s["range"]["min"].as_f64().expect("range.min"),
                s["range"]["max"].as_f64().expect("range.max"),
            )
        };

        assert_eq!(hgt.levels.len(), STANDARD_HEIGHTS_DKM.len());
        let mut seen = std::collections::HashSet::new();
        for level in hgt.level_values() {
            let (_, standard) = STANDARD_HEIGHTS_DKM
                .iter()
                .find(|(l, _)| *l == level)
                .unwrap_or_else(|| panic!("no reference height for level {level}"));
            for requested in ["", "default", "DEFAULT"] {
                let style = hgt.effective_style(requested, Some(&level));
                assert!(
                    styles["styles"].get(style).is_some(),
                    "{level}: style '{style}' is not in geopotential.json"
                );
                let (min, max) = range_of(style);
                // the standard height is well inside the ramp, not at an end colour
                let margin = (max - min) * 0.1;
                assert!(
                    min + margin < *standard && *standard < max - margin,
                    "{level}: default style '{style}' ({min}..{max} dkm) does not hold {standard} dkm"
                );
                // and the ramp is not a catch-all: no other level's surface is in it
                for (other, height) in STANDARD_HEIGHTS_DKM {
                    if *other != level {
                        assert!(
                            *height < min || *height > max,
                            "{level}: '{style}' also spans the {other} surface"
                        );
                    }
                }
            }
            seen.insert(hgt.effective_style("", Some(&level)).to_string());
        }
        assert_eq!(seen.len(), hgt.levels.len(), "one ramp per level");

        // request spellings of one level; no level = the default level (500 mb)
        assert_eq!(
            hgt.effective_style("default", Some("850_mb")),
            "height_850mb"
        );
        assert_eq!(hgt.effective_style("", Some("850 MB")), "height_850mb");
        assert_eq!(hgt.effective_style("", None), "gradient");
        assert_eq!(hgt.effective_style("", Some("default")), "gradient");
        assert_eq!(hgt.default_style(), Some("gradient"));
        // an explicit style is never replaced
        assert_eq!(hgt.effective_style("isolines", Some("850 mb")), "isolines");
        assert_eq!(hgt.effective_style("gradient", Some("850 mb")), "gradient");
        // a level the layer does not have: the style file's default
        assert_eq!(hgt.effective_style("default", Some("42 mb")), "default");

        // layers without level_styles are untouched
        let tmp = r.get_layer("gfs_TMP").expect("gfs_TMP");
        assert!(tmp.level_styles.is_empty());
        assert_eq!(tmp.effective_style("default", Some("850 mb")), "default");
        assert_eq!(tmp.effective_style("", None), "");
        assert_eq!(tmp.default_style(), None);
    }

    /// Capabilities list the default level's style first (WMS) / as isDefault
    /// (WMTS) and say which levels each per-level style is the default of.
    #[test]
    fn capabilities_styles_reflect_the_per_level_defaults() {
        use crate::handlers::common::{get_styles_xml_for_layer, get_wmts_styles_xml_for_layer};
        let r = real_layers();
        let hgt = r.get_layer("gfs_HGT").expect("gfs_HGT");
        let path = r.get_style_path(hgt);

        let wms = get_styles_xml_for_layer(&path, Some(hgt));
        assert!(
            wms.starts_with("<Style><Name>gradient</Name><Title>Geopotential Height</Title><Abstract>Default style for ELEVATION 500 mb</Abstract></Style>"),
            "{wms}"
        );
        assert!(
            wms.contains("<Style><Name>height_850mb</Name><Title>Geopotential Height (850 mb)</Title><Abstract>Default style for ELEVATION 850 mb</Abstract></Style>"),
            "{wms}"
        );
        // a style that is no level's default has no such note
        assert!(
            wms.contains(
                "<Style><Name>isolines</Name><Title>Geopotential Contours</Title></Style>"
            ),
            "{wms}"
        );
        let wmts = get_wmts_styles_xml_for_layer(&path, Some(hgt));
        assert_eq!(wmts.matches("isDefault").count(), 1, "{wmts}");
        assert!(
            wmts.contains(r#"<Style isDefault="true"><ows:Title>Geopotential Height</ows:Title><ows:Abstract>Default style for ELEVATION 500 mb</ows:Abstract><ows:Identifier>gradient</ows:Identifier></Style>"#),
            "{wmts}"
        );
        assert!(
            wmts.contains("<Style><ows:Title>Geopotential Height (850 mb)</ows:Title><ows:Abstract>Default style for ELEVATION 850 mb</ows:Abstract><ows:Identifier>height_850mb</ows:Identifier></Style>"),
            "{wmts}"
        );

        // the advertised default follows the layer's default level, not the style file
        let mut low = hgt.clone();
        for level in &mut low.levels {
            level.default = level.value == "850 mb";
        }
        assert!(get_styles_xml_for_layer(&path, Some(&low))
            .starts_with("<Style><Name>height_850mb</Name>"));
        let wmts = get_wmts_styles_xml_for_layer(&path, Some(&low));
        assert_eq!(wmts.matches("isDefault").count(), 1);
        assert!(wmts.contains(
            r#"<Style isDefault="true"><ows:Title>Geopotential Height (850 mb)</ows:Title>"#
        ));

        // without a layer (or without level_styles) nothing changes
        let plain = get_styles_xml_for_layer(&path, None);
        assert!(plain
            .starts_with("<Style><Name>gradient</Name><Title>Geopotential Height</Title></Style>"));
        assert!(!plain.contains("Abstract"));

        // ELEVATION default advertised = the level served by default, if held
        let held: Vec<String> = ["1000 mb", "850 mb", "500 mb"].map(String::from).to_vec();
        assert_eq!(hgt.advertised_default_level(&held), Some("500 mb"));
        assert_eq!(hgt.advertised_default_level(&held[..2]), None);
    }

    #[test]
    fn level_styles_naming_an_unknown_level_or_style_are_dropped() {
        let mut layer = LayerConfig {
            id: "x_HGT".to_string(),
            style_file: "geopotential.json".to_string(),
            levels: ["500 mb", "850 mb"]
                .into_iter()
                .map(|v| LevelConfig {
                    value: v.to_string(),
                    default: v == "500 mb",
                })
                .collect(),
            level_styles: [
                ("850 mb", "height_850mb"),
                ("500 mb", "no_such_style"),
                ("7 mb", "gradient"),
            ]
            .into_iter()
            .map(|(l, s)| (l.to_string(), s.to_string()))
            .collect(),
            ..Default::default()
        };
        let names = vec!["gradient".to_string(), "height_850mb".to_string()];
        let problems = layer.prune_level_styles(Some(&names));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems
            .iter()
            .any(|p| p.contains("'500 mb'") && p.contains("no_such_style")));
        assert!(problems.iter().any(|p| p.contains("key '7 mb'")));
        assert_eq!(layer.level_styles.len(), 1);
        assert_eq!(layer.effective_style("", Some("850 mb")), "height_850mb");
        // the dropped level falls back to the style file's default
        assert_eq!(layer.effective_style("default", None), "default");

        // the shipped configuration has nothing to drop
        let r = real_layers();
        for model in r.models() {
            for layer in &r.get_model(model).unwrap().layers {
                let mut copy = layer.clone();
                let names = style_names_in(&r.get_style_path(layer));
                assert_eq!(
                    copy.prune_level_styles(names.as_deref()),
                    Vec::<String>::new()
                );
            }
        }
    }

    /// gfs_ICETK (metres) used the 0-1 concentration ramp of sea_ice.json.
    #[test]
    fn sea_ice_thickness_has_its_own_thickness_ramp() {
        let r = real_layers();
        let icetk = r.get_layer("gfs_ICETK").expect("gfs_ICETK");
        assert_eq!(icetk.style_file, "ice_thickness.json");
        let styles = style_json("ice_thickness.json");
        let defaults: Vec<_> = styles["styles"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, s)| s["default"] == true)
            .collect();
        assert_eq!(defaults.len(), 1);
        let (name, style) = defaults[0];
        assert_eq!(name, "thickness");
        assert_eq!(style["units"], "m");
        assert_eq!(style["range"]["min"], 0);
        assert_eq!(style["range"]["max"], 5);
        // concentration keeps its own file and default
        assert_eq!(
            r.get_layer("gfs_ICEC").map(|l| l.style_file.as_str()),
            Some("sea_ice.json")
        );
    }
}
