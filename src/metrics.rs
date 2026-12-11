use serde_json::Value;

use crate::pacing::{mode_priority, operating_mode_priority};
use crate::util::{display_or, finite_float};

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn format_float(value: f64) -> String {
    format!("{value:?}")
}

struct Metric {
    name: &'static str,
    help: &'static str,
    samples: Vec<(String, String)>,
}

impl Metric {
    fn new(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            samples: Vec::new(),
        }
    }

    fn render(&self, lines: &mut Vec<String>) {
        if self.samples.is_empty() {
            return;
        }
        lines.push(format!("# HELP {} {}", self.name, self.help));
        lines.push(format!("# TYPE {} gauge", self.name));
        for (labels, value) in &self.samples {
            lines.push(format!("{}{{{labels}}} {value}", self.name));
        }
    }
}

pub fn render_prometheus_metrics(overview: &Value) -> String {
    let is_empty = overview.as_object().is_none_or(|map| map.is_empty());
    if is_empty {
        return String::new();
    }
    let no_pools = Vec::new();
    let pools = overview
        .get("pools")
        .and_then(Value::as_array)
        .unwrap_or(&no_pools);

    let mut used = Metric::new("annona_pool_used_pct", "Weekly subscription quota used percentage.");
    let mut remaining = Metric::new("annona_pool_remaining_pct", "Weekly subscription quota remaining percentage.");
    let mut ideal = Metric::new("annona_pool_ideal_used_pct", "Ideal weekly quota used percentage to reach target at reset.");
    let mut gap = Metric::new("annona_pool_gap_pct", "Pacing gap (ideal_used_pct - used_pct); positive means spare headroom.");
    let mut five_hour = Metric::new("annona_pool_five_hour_used_pct", "Five-hour rolling window quota used percentage.");
    let mut hours = Metric::new("annona_pool_hours_until_reset", "Hours remaining until weekly quota reset.");
    let mut projected = Metric::new("annona_pool_projected_remaining_pct", "Projected remaining weekly quota percentage at reset.");
    let mut concurrency = Metric::new("annona_pool_recommended_concurrency", "Recommended agent concurrency for this pool.");
    let mut min_subagents = Metric::new("annona_pool_min_subagents", "Minimum active subagents floor in BURN mode.");
    let mut max_subagents = Metric::new("annona_pool_max_subagents", "Maximum active subagents cap in ECONOMY mode.");
    let mut mode_metric = Metric::new("annona_pool_mode_priority", "Current pacing mode priority (4=SURGE..0=COOLDOWN).");
    let mut operating = Metric::new("annona_pool_operating_mode", "Current 3-tier operating mode (2=BURN, 1=STANDARD, 0=ECONOMY).");
    let mut cost = Metric::new("annona_pool_cost_7d_usd", "Local API-equivalent 7-day spend in USD.");

    for pool in pools {
        let pool_id = escape_label(&display_or(pool.get("pool_id"), "unknown"));
        let provider = escape_label(&display_or(pool.get("provider"), "unknown"));
        let labels = format!("pool=\"{pool_id}\",provider=\"{provider}\"");
        let pacing = pool.get("pacing").unwrap_or(&Value::Null);
        let spend = pool.get("spend").unwrap_or(&Value::Null);

        let bindings: [(Option<&Value>, &mut Metric); 11] = [
            (pacing.get("used_pct"), &mut used),
            (pacing.get("remaining_pct"), &mut remaining),
            (pacing.get("ideal_used_pct"), &mut ideal),
            (pacing.get("gap_pct"), &mut gap),
            (pacing.get("five_hour_used_pct"), &mut five_hour),
            (pacing.get("hours_until_reset"), &mut hours),
            (pacing.get("projected_remaining_at_reset"), &mut projected),
            (pacing.get("recommended_concurrency"), &mut concurrency),
            (pacing.get("min_subagents"), &mut min_subagents),
            (pacing.get("max_subagents"), &mut max_subagents),
            (spend.get("cost_7d_usd"), &mut cost),
        ];
        for (raw, metric) in bindings {
            if let Some(number) = finite_float(raw) {
                metric.samples.push((labels.clone(), format_float(number)));
            }
        }

        let mode = display_or(pacing.get("mode"), "OBSERVE_ONLY");
        mode_metric.samples.push((
            format!("{labels},mode=\"{}\"", escape_label(&mode)),
            mode_priority(&mode).to_string(),
        ));
        let operating_mode = display_or(pacing.get("operating_mode"), "ECONOMY");
        operating.samples.push((
            format!("{labels},operating_mode=\"{}\"", escape_label(&operating_mode)),
            operating_mode_priority(&operating_mode).to_string(),
        ));
    }

    let mut lines: Vec<String> = Vec::new();
    for metric in [
        &used, &remaining, &ideal, &gap, &five_hour, &hours, &projected, &concurrency,
        &min_subagents, &max_subagents, &mode_metric, &operating, &cost,
    ] {
        metric.render(&mut lines);
    }

    let colab = overview.get("colab").filter(|value| value.is_object());
    if let Some(balance) = colab.and_then(|value| finite_float(value.get("balance_cu"))) {
        lines.push("# HELP annona_colab_balance_cu Remaining Google Colab compute units from Fornax.".to_string());
        lines.push("# TYPE annona_colab_balance_cu gauge".to_string());
        lines.push(format!("annona_colab_balance_cu {}", format_float(balance)));
    }

    if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    }
}
