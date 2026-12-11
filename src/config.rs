use crate::Gauge;
use serde::{Deserialize, Deserializer};
use slint::ModelRc;
use std::{collections::HashMap, error::Error, fs::File, io::BufReader, path::Path, time::Instant};

#[cfg(target_os = "linux")]
use std::{io::ErrorKind, path::PathBuf};

pub(super) const DEFAULT_CONFIG_PATH: &str = "config/config.json";
pub(super) type SignalGaugeMap = HashMap<String, (usize, Option<Instant>)>;

#[derive(Deserialize)]
pub(super) struct Config {
    active_dashboard_id: String,
    dashboards: Vec<Dashboard>,
    #[cfg(target_os = "linux")]
    can_dbcs: Option<HashMap<String, Vec<PathBuf>>>,
}

#[cfg(target_os = "linux")]
#[derive(Deserialize)]
struct DbcCatalogEntry {
    path: PathBuf,
    enabled: Option<bool>,
    #[serde(default)]
    priority: i32,
}

impl Config {
    pub(super) fn load(path: impl AsRef<Path>) -> Result<Self, Box<dyn Error>> {
        let reader = BufReader::new(File::open(path)?);
        Ok(serde_json::from_reader(reader)?)
    }

    pub(super) fn active_dashboard(&self) -> Option<&Dashboard> {
        self.dashboards
            .iter()
            .find(|dashboard| dashboard.id == self.active_dashboard_id)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn can_dbcs(
        &self,
        config_dir: &Path,
    ) -> Result<HashMap<String, Vec<PathBuf>>, Box<dyn Error>> {
        if let Some(can_dbcs) = &self.can_dbcs {
            return Ok(can_dbcs.clone());
        }

        let path = config_dir.join("dbc_catalog.json");
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(err) => return Err(format!("Cannot open {}: {err}", path.display()).into()),
        };
        let catalog: HashMap<String, Vec<DbcCatalogEntry>> =
            serde_json::from_reader(BufReader::new(file))
                .map_err(|err| format!("Cannot parse {}: {err}", path.display()))?;

        Ok(catalog
            .into_iter()
            .map(|(bus, mut entries)| {
                // Load lower priorities first so later definitions take precedence.
                entries.sort_by(|a, b| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| a.path.cmp(&b.path))
                });
                let paths = entries
                    .into_iter()
                    .filter(|entry| entry.enabled.unwrap_or(true))
                    .map(|entry| entry.path)
                    .collect();
                (bus, paths)
            })
            .collect())
    }
}

#[derive(Deserialize)]
pub(super) struct DisplayConfig {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) bg_color: [u8; 3],
}

#[derive(Deserialize)]
pub(super) struct Dashboard {
    id: String,
    pub(super) display: DisplayConfig,
    gauges: Vec<GaugeConfig>,
}

impl Dashboard {
    pub(super) fn gauge_rows(&self) -> (Vec<Gauge>, SignalGaugeMap) {
        let mut rows = Vec::with_capacity(self.gauges.len());
        let mut signal_gauges = HashMap::new();
        for (index, gauge) in self.gauges.iter().enumerate() {
            if let Some(signal) = gauge.signal.as_ref().filter(|signal| !signal.is_empty()) {
                signal_gauges.insert(signal.clone(), (index, None));
            }
            rows.push(Gauge::from(gauge));
        }
        (rows, signal_gauges)
    }
}

#[derive(Deserialize)]
struct GaugeConfig {
    r#type: String,
    label: String,
    signal: Option<String>,
    box_xywh: [i32; 4],
    min_val: f32,
    max_val: f32,
    value: Option<f32>,
    default_value: Option<i32>,
    decimal_places: Option<i32>,
    show_value: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_color")]
    box_color: Option<Option<GaugeColor>>,
    #[serde(default, deserialize_with = "deserialize_optional_color")]
    border_color: Option<Option<GaugeColor>>,
    fill_color: Option<GaugeColor>,
    text_color: Option<GaugeColor>,
    min_color: Option<GaugeColor>,
    max_color: Option<GaugeColor>,
    neg_color: Option<GaugeColor>,
    pos_color: Option<GaugeColor>,
    gradient_text: Option<bool>,
    gradient_box: Option<bool>,
    gradient_border: Option<bool>,
    gradient_fill: Option<bool>,
    vertical: Option<bool>,
}

type GaugeColor = [i32; 3];

// Omitted uses the Slint default. An explicit null disables drawing this color.
fn deserialize_optional_color<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<GaugeColor>>, D::Error> {
    Option::<GaugeColor>::deserialize(deserializer).map(Some)
}

fn optional_color(color: Option<Option<GaugeColor>>, default: ModelRc<i32>) -> ModelRc<i32> {
    match color {
        None => default,
        Some(None) => ModelRc::default(),
        Some(Some(rgb)) => rgb.into(),
    }
}

impl From<&GaugeConfig> for Gauge {
    fn from(config: &GaugeConfig) -> Self {
        let defaults = Self::default();
        Self {
            r#type: config.r#type.as_str().into(),
            label: config.label.as_str().into(),
            box_xywh: config.box_xywh.into(),
            min_val: config.min_val,
            max_val: config.max_val,
            value: config.value.unwrap_or(defaults.value),
            is_stale: true,
            default_value: config.default_value.unwrap_or(defaults.default_value),
            decimal_places: config.decimal_places.unwrap_or(defaults.decimal_places),
            show_value: config.show_value.unwrap_or(defaults.show_value),
            box_color: optional_color(config.box_color, defaults.box_color),
            border_color: optional_color(config.border_color, defaults.border_color),
            fill_color: config.fill_color.map_or(defaults.fill_color, Into::into),
            text_color: config.text_color.map_or(defaults.text_color, Into::into),
            min_color: config.min_color.map_or(defaults.min_color, Into::into),
            max_color: config.max_color.map_or(defaults.max_color, Into::into),
            neg_color: config.neg_color.map_or(defaults.neg_color, Into::into),
            pos_color: config.pos_color.map_or(defaults.pos_color, Into::into),
            gradient_text: config.gradient_text.unwrap_or(defaults.gradient_text),
            gradient_box: config.gradient_box.unwrap_or(defaults.gradient_box),
            gradient_border: config.gradient_border.unwrap_or(defaults.gradient_border),
            gradient_fill: config.gradient_fill.unwrap_or(defaults.gradient_fill),
            vertical: config.vertical.unwrap_or(defaults.vertical),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, DEFAULT_CONFIG_PATH};
    use slint::Model;
    use std::path::Path;

    #[test]
    fn loads_bundled_trev5_dashboard() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(DEFAULT_CONFIG_PATH);
        let config = Config::load(path).unwrap();
        let dashboard = config.active_dashboard().unwrap();
        assert!(dashboard.display.width > 0 && dashboard.display.height > 0);
        let (rows, signal_gauges) = dashboard.gauge_rows();
        assert!(!rows.is_empty());
        assert_eq!(signal_gauges.get("VCU_Speed_MPH"), Some(&(0, None)));
    }

    #[test]
    fn maps_trev5_gauge_fields() {
        let config: Config = serde_json::from_str(r#"{
            "active_dashboard_id": "driving",
            "dashboards": [{
                "id": "driving",
                "display": {"width": 800, "height": 480, "bg_color": [17, 24, 39]},
                "gauges": [
                    {"type": "SimpleGauge", "label": "SPEED", "box_xywh": [0, 0, 100, 100],
                     "min_val": 0, "max_val": 99, "show_value": false, "border_color": null},
                    {"type": "UnsignedLinearGauge", "label": "VOLTAGE", "box_xywh": [100, 0, 100, 100],
                     "min_val": 300, "max_val": 455, "value": 400, "vertical": false,
                     "signal": "HVC_Pack_Voltage",
                     "box_color": [35, 49, 70], "fill_color": [48, 150, 112]},
                    {"type": "SignedLinearGauge", "label": "CURRENT", "box_xywh": [0, 100, 100, 100],
                     "min_val": -200, "max_val": 200, "value": -80, "neg_color": [190, 78, 75]}
                ]
            }]
        }"#).unwrap();
        let dashboard = config.active_dashboard().unwrap();
        assert_eq!(dashboard.display.bg_color, [17, 24, 39]);
        let (rows, signal_gauges) = dashboard.gauge_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(signal_gauges.len(), 1);
        assert_eq!(signal_gauges.get("HVC_Pack_Voltage"), Some(&(1, None)));
        assert_eq!(rows[0].r#type.as_str(), "SimpleGauge");
        assert!(!rows[0].show_value);
        assert_eq!(rows[0].border_color.row_count(), 0);
        assert_eq!(rows[1].r#type.as_str(), "UnsignedLinearGauge");
        assert_eq!(rows[1].value, 400.0);
        assert!(!rows[1].vertical);
        assert_eq!(rows[1].box_color.row_data(0), Some(35));
        assert_eq!(rows[1].fill_color.row_data(1), Some(150));
        assert_eq!(rows[2].r#type.as_str(), "SignedLinearGauge");
        assert_eq!(rows[2].value, -80.0);
        assert_eq!(rows[2].neg_color.row_data(0), Some(190));
    }
}
