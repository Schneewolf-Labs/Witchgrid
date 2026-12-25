//! `GET /metrics`, following v0.9.7 `cp/cp.hml::handle_metrics` over
//! `nodes_for_dashboard`.
//!
//! The exposition is built from the registry rows only (no agent calls).
//! Values are printed the way Hemlock's `"" + v` prints them. The release
//! reads them from `parse(hardware_json)`, and the text it stored there was
//! its own `stringify` output, so an integral float (`1.0`) comes back as an
//! integer (`1`). Rows written by the Rust registry hold serde text, so the
//! parsed hardware is passed through Hemlock's `stringify`/`parse` once
//! ([`hemlock_stored`]) to read the same values on either kind of database.
//!
//! Safety deviation: the release interpolates `node_id` and GPU `index`
//! into label values unescaped, so a registrant can inject series (a `"`
//! or newline in a node id). Label values are escaped here as the
//! Prometheus text format requires (`\\`, `\"`, `\n`); ids without those
//! characters render byte-for-byte as in the release.
//!
//! Fixed release defect (rust-agent/DEVIATIONS.md C60): the release throws,
//! and so answers 500 for the whole fleet, when one GPU entry lacks
//! `index`, `free_mb` or `total_mb` (or `free_mb`/`total_mb` cannot be
//! subtracted), when `gpus` cannot be iterated, or when the stored report
//! is not an object. Here such a GPU entry, that node's `gpus` member or
//! its hardware series are skipped; every other series is emitted.
//!
//! Fixed release defect (C63): the release prints whatever the agent
//! reported as the sample value (`"8"`, `true`, `"hot"`, `[1,2]`), which
//! is not valid Prometheus text and fails the whole scrape for most
//! parsers. Here a sample whose value is not a finite JSON number is
//! omitted; its series' other samples and every other series are emitted.
//!
//! Fixed release defect (C64): an unparsable stored hardware report (bad
//! JSON in `nodes.hardware_json`) is a 500 in the release. Here that node is
//! exported without hardware series.

use std::sync::Arc;

use rusqlite::types::Value as Sql;

use crate::App;
use crate::config::VERSION;
use crate::hjson::{self, HValue};
use crate::hrt::{self, Item};
use crate::http::Reply;
use crate::hval::{HResult, Internal};

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// The `nodes_for_dashboard` fields the exposition reads.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub node_id: HValue,
    /// `parse(hardware_json)`.
    pub hardware: HValue,
    /// `null`, or `auto_restart == 1`.
    pub auto_restart: Option<bool>,
    pub age_seconds: HValue,
}

/// `nodes_for_dashboard`: every node, `registered_at desc`, with the age of
/// its last heartbeat in whole seconds. Unparsable hardware reads as no
/// report (C64).
pub fn dashboard_nodes(db: &rusqlite::Connection) -> HResult<Vec<NodeRow>> {
    let mut statement = db.prepare(
        "select node_id, hardware_json, auto_restart, \
         cast((julianday('now') - julianday(last_seen_at)) * 86400 as integer) as age_seconds \
         from nodes order by registered_at desc",
    )?;
    let rows: Vec<(Sql, Sql, Sql, Sql)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (node_id, hardware, auto_restart, age) in rows {
        let text = crate::settings::sql_value(hardware).concat_text();
        let hardware = hjson::parse_str(&text)
            .map_err(Internal)
            .and_then(|parsed| hemlock_stored(&parsed))
            .unwrap_or(HValue::Null);
        let auto_restart = match auto_restart {
            Sql::Null => None,
            Sql::Integer(i) => Some(i == 1),
            Sql::Real(r) => Some(r == 1.0),
            Sql::Text(_) | Sql::Blob(_) => Some(false),
        };
        out.push(NodeRow {
            node_id: crate::settings::sql_value(node_id),
            hardware,
            auto_restart,
            age_seconds: crate::settings::sql_value(age),
        });
    }
    Ok(out)
}

/// The value the release would read back from its own stored text:
/// `parse(stringify(v))`.
pub fn hemlock_stored(value: &HValue) -> HResult<HValue> {
    hjson::parse_str(&value.stringify()).map_err(Internal)
}

/// A Prometheus label value. Differs from the release only for `\`, `"`
/// and newline, which the release writes raw.
pub fn label_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Hemlock `a - b` on two JSON numbers.
fn subtract(a: &HValue, b: &HValue) -> Result<HValue, String> {
    Ok(match (a, b) {
        (HValue::Int(x), HValue::Int(y)) => HValue::Int(x.wrapping_sub(*y)),
        (HValue::Int(x), HValue::Float(y)) => HValue::Float(*x as f64 - y),
        (HValue::Float(x), HValue::Int(y)) => HValue::Float(x - *y as f64),
        (HValue::Float(x), HValue::Float(y)) => HValue::Float(x - y),
        (x, y) => {
            return Err(format!(
                "Cannot subtract {} from {}",
                hrt::type_name(y),
                hrt::type_name(x)
            ));
        }
    })
}

/// `g.key` on a for-in item: throws for a non-object or a missing member.
fn required<'a>(item: &'a Item, key: &str) -> Result<&'a HValue, String> {
    match item {
        Item::Value(value @ HValue::Obj(_)) => value
            .get(key)
            .ok_or_else(|| format!("Object has no field '{key}'")),
        Item::Value(value) => Err(hrt::property_error(key, hrt::type_name(value))),
        Item::Rune(_) => Err(hrt::property_error(key, "rune")),
    }
}

/// A GPU entry's `(index, free_mb, total_mb, total_mb - free_mb)`, or the
/// release's throw for an entry the exposition skips.
fn gpu_memory(g: &Item) -> Result<(&HValue, &HValue, &HValue, HValue), String> {
    let index = required(g, "index")?;
    let free = required(g, "free_mb")?;
    let total = required(g, "total_mb")?;
    Ok((index, free, total, subtract(total, free)?))
}

/// The sample text of a value, or none when it is not a finite JSON
/// number (C63): the release prints strings, bools, arrays and objects.
/// The printed text must read back as a finite number too: the release's
/// 15-digit float form rounds a value near `f64::MAX` past it, which a
/// Prometheus parser rejects as out of range.
fn sample(value: &HValue) -> Option<String> {
    if !crate::dashboard::is_finite_number(value) {
        return None;
    }
    let text = value.concat_text();
    text.parse::<f64>()
        .is_ok_and(f64::is_finite)
        .then_some(text)
}

/// `"" + n.age_seconds < STALE_NODE_SECONDS`.
fn is_up(age: &HValue, stale_seconds: i64) -> Result<bool, String> {
    match age {
        HValue::Int(a) => Ok(*a < stale_seconds),
        HValue::Float(a) => Ok(*a < stale_seconds as f64),
        other => Err(format!("Cannot compare {} with i32", hrt::type_name(other))),
    }
}

/// The exposition text, in the release's metric order and series order.
pub fn render(nodes: &[NodeRow], stale_seconds: i64) -> Result<String, String> {
    let mut node_up = String::new();
    let mut last_seen = String::new();
    let mut auto = String::new();
    let mut ram_free = String::new();
    let mut ram_total = String::new();
    let mut cpu_cores = String::new();
    let mut gpu_free = String::new();
    let mut gpu_total = String::new();
    let mut gpu_used = String::new();
    let mut gpu_power = String::new();
    let mut gpu_temp = String::new();
    let mut cpu_temp = String::new();

    for n in nodes {
        let node = label_value(&n.node_id.concat_text());
        let nl = format!("{{node=\"{node}\"}}");
        let up = if is_up(&n.age_seconds, stale_seconds)? {
            "1"
        } else {
            "0"
        };
        node_up.push_str(&format!("witchgrid_node_up{nl} {up}\n"));
        last_seen.push_str(&format!(
            "witchgrid_node_last_seen_seconds{nl} {}\n",
            n.age_seconds.concat_text()
        ));
        if let Some(ar) = n.auto_restart {
            auto.push_str(&format!(
                "witchgrid_node_auto_restart{nl} {}\n",
                if ar { "1" } else { "0" }
            ));
        }
        // A report that is not an object has no hardware series (C60; the
        // release throws on it).
        let hw = match &n.hardware {
            hw @ HValue::Obj(_) => hw.clone(),
            _ => HValue::Obj(Vec::new()),
        };
        let field = |key: &str| hrt::opt(&hw, key);
        for (key, out, name) in [
            ("ram_free_mb", &mut ram_free, "witchgrid_node_ram_free_mb"),
            (
                "ram_total_mb",
                &mut ram_total,
                "witchgrid_node_ram_total_mb",
            ),
            ("cpu_cores", &mut cpu_cores, "witchgrid_node_cpu_cores"),
            (
                "cpu_temp_c",
                &mut cpu_temp,
                "witchgrid_node_cpu_temp_celsius",
            ),
        ] {
            if let Some(v) = field(key)?.and_then(sample) {
                out.push_str(&format!("{name}{nl} {v}\n"));
            }
        }
        let gpus = field("gpus")?.cloned().unwrap_or(HValue::Arr(Vec::new()));
        for g in hrt::for_in(&gpus).unwrap_or_default() {
            let Ok((index, free, total, used)) = gpu_memory(&g) else {
                continue;
            };
            let index = label_value(&index.concat_text());
            let gl = format!("{{node=\"{node}\",gpu=\"{index}\"}}");
            for (value, out, name) in [
                (Some(free), &mut gpu_free, "witchgrid_gpu_free_mb"),
                (Some(total), &mut gpu_total, "witchgrid_gpu_total_mb"),
                (Some(&used), &mut gpu_used, "witchgrid_gpu_used_mb"),
                (
                    g.opt("power_draw_w")?,
                    &mut gpu_power,
                    "witchgrid_gpu_power_watts",
                ),
                (
                    g.opt("temp_c")?,
                    &mut gpu_temp,
                    "witchgrid_gpu_temp_celsius",
                ),
            ] {
                if let Some(v) = value.and_then(sample) {
                    out.push_str(&format!("{name}{gl} {v}\n"));
                }
            }
        }
    }

    let block = |name: &str, help: &str, series: &str| {
        format!("# HELP {name} {help}\n# TYPE {name} gauge\n{series}")
    };
    Ok([
        block(
            "witchgrid_build_info",
            "Witchgrid version, value always 1",
            &format!("witchgrid_build_info{{version=\"{VERSION}\"}} 1\n"),
        ),
        block(
            "witchgrid_up",
            "1 if the control plane is serving requests",
            "witchgrid_up 1\n",
        ),
        block(
            "witchgrid_nodes_total",
            "Number of registered nodes (fresh or stale)",
            &format!("witchgrid_nodes_total {}\n", nodes.len()),
        ),
        block(
            "witchgrid_node_up",
            &format!("1 if the node's last heartbeat is within {stale_seconds}s"),
            &node_up,
        ),
        block(
            "witchgrid_node_last_seen_seconds",
            "Seconds since the node's last heartbeat",
            &last_seen,
        ),
        block(
            "witchgrid_node_auto_restart",
            "1 if the agent's auto-restart watchdog is enabled",
            &auto,
        ),
        block(
            "witchgrid_node_cpu_cores",
            "CPU cores reported by the node",
            &cpu_cores,
        ),
        block(
            "witchgrid_node_ram_free_mb",
            "Free system RAM (MB)",
            &ram_free,
        ),
        block(
            "witchgrid_node_ram_total_mb",
            "Total system RAM (MB)",
            &ram_total,
        ),
        block("witchgrid_gpu_free_mb", "Free VRAM per GPU (MB)", &gpu_free),
        block(
            "witchgrid_gpu_total_mb",
            "Total VRAM per GPU (MB)",
            &gpu_total,
        ),
        block("witchgrid_gpu_used_mb", "Used VRAM per GPU (MB)", &gpu_used),
        block(
            "witchgrid_gpu_power_watts",
            "Current GPU power draw (W)",
            &gpu_power,
        ),
        block(
            "witchgrid_gpu_temp_celsius",
            "Current GPU temperature (C)",
            &gpu_temp,
        ),
        block(
            "witchgrid_node_cpu_temp_celsius",
            "Current CPU package temperature (C)",
            &cpu_temp,
        ),
    ]
    .concat())
}

/// `GET /metrics` (read tier).
pub fn handle(app: &Arc<App>) -> HResult<Reply> {
    let nodes = dashboard_nodes(&app.db())?;
    let body = render(&nodes, app.config.stale_node_seconds).map_err(Internal)?;
    Ok(Reply::json(200, body).header("content-type", CONTENT_TYPE))
}

#[cfg(test)]
mod tests {
    /// The build_info sample: this crate's version (C30 reversed, #72).
    const BUILD_INFO: &str = concat!(
        "witchgrid_build_info{version=\"",
        env!("CARGO_PKG_VERSION"),
        "\"} 1"
    );

    use super::*;

    fn node(id: &str, hardware: &str, auto: Option<bool>, age: i64) -> NodeRow {
        NodeRow {
            node_id: HValue::Str(id.into()),
            hardware: hemlock_stored(&hjson::parse_str(hardware).unwrap()).unwrap(),
            auto_restart: auto,
            age_seconds: HValue::Int(age),
        }
    }

    fn series(text: &str) -> Vec<&str> {
        text.lines().filter(|l| !l.starts_with('#')).collect()
    }

    #[test]
    fn empty_fleet_keeps_every_help_and_type_block() {
        let text = render(&[], 90).unwrap();
        assert!(text.starts_with(concat!(
            "# HELP witchgrid_build_info Witchgrid version, value always 1\n\
             # TYPE witchgrid_build_info gauge\nwitchgrid_build_info{version=\"",
            env!("CARGO_PKG_VERSION"),
            "\"} 1\n"
        )));
        assert_eq!(
            series(&text),
            [BUILD_INFO, "witchgrid_up 1", "witchgrid_nodes_total 0"]
        );
        assert_eq!(text.matches("# TYPE ").count(), 15);
        assert!(
            text.contains(
                "# HELP witchgrid_node_up 1 if the node's last heartbeat is within 90s\n"
            )
        );
        assert!(text.ends_with("# TYPE witchgrid_node_cpu_temp_celsius gauge\n"));
    }

    #[test]
    fn numbers_print_as_hemlock_reads_its_stored_hardware() {
        let n = node(
            "n1",
            r#"{"ram_free_mb":1.0,"ram_total_mb":1.5,"cpu_cores":"8","cpu_temp_c":1e20,
                "gpus":[{"index":0,"free_mb":0.5,"total_mb":250.5,"power_draw_w":0.1,"temp_c":true},
                        {"index":"x","free_mb":10.0,"total_mb":20,"power_draw_w":null},
                        {"index":1,"free_mb":9007199254740993,"total_mb":3,"temp_c":"hot"}]}"#,
            Some(true),
            0,
        );
        let stale = node("old", "{}", Some(false), 120);
        let text = render(&[n, stale], 90).unwrap();
        let lines = series(&text);
        for expected in [
            "witchgrid_nodes_total 2",
            "witchgrid_node_up{node=\"n1\"} 1",
            "witchgrid_node_up{node=\"old\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"old\"} 120",
            "witchgrid_node_auto_restart{node=\"old\"} 0",
            "witchgrid_node_ram_free_mb{node=\"n1\"} 1",
            "witchgrid_node_ram_total_mb{node=\"n1\"} 1.5",
            "witchgrid_node_cpu_temp_celsius{node=\"n1\"} 1e+20",
            "witchgrid_gpu_used_mb{node=\"n1\",gpu=\"0\"} 250.0",
            "witchgrid_gpu_free_mb{node=\"n1\",gpu=\"x\"} 10",
            "witchgrid_gpu_used_mb{node=\"n1\",gpu=\"x\"} 10",
            "witchgrid_gpu_used_mb{node=\"n1\",gpu=\"1\"} -9007199254740990",
            "witchgrid_gpu_power_watts{node=\"n1\",gpu=\"0\"} 0.1",
        ] {
            assert!(lines.contains(&expected), "{expected} missing from\n{text}");
        }
        assert_eq!(text.matches("witchgrid_gpu_power_watts{").count(), 1);
        // C63: the release prints these as `8`, `true` and `hot`; a value
        // that is not a finite number is omitted.
        assert!(!text.contains("witchgrid_node_cpu_cores{"), "{text}");
        assert!(!text.contains("witchgrid_gpu_temp_celsius{"), "{text}");
        assert_exposition(&text);
        assert!(!text.contains("witchgrid_node_ram_free_mb{node=\"old\"}"));
    }

    #[test]
    fn missing_fields_and_malformed_gpus_are_skipped() {
        let objects = node(
            "n",
            r#"{"gpus":null,"ram_free_mb":null,"cpu_cores":[1,2],"ram_total_mb":{"x":1}}"#,
            None,
            0,
        );
        let text = render(&[objects], 90).unwrap();
        // C63: the release prints `[1,2]` and `{"x":1}` as sample values.
        assert!(!text.contains("witchgrid_node_cpu_cores{"), "{text}");
        assert!(!text.contains("witchgrid_node_ram_total_mb{"), "{text}");
        assert_exposition(&text);
        assert!(!text.contains("witchgrid_node_auto_restart{"));
        let gpus_object = node(
            "n",
            r#"{"gpus":{"k":{"index":0,"free_mb":1,"total_mb":3}}}"#,
            None,
            0,
        );
        assert!(
            render(&[gpus_object], 90)
                .unwrap()
                .contains("witchgrid_gpu_used_mb{node=\"n\",gpu=\"0\"} 2\n")
        );
        // C60: each of these failed the whole scrape in the release; the
        // malformed entries (or member, or report) are skipped and every
        // other series is still emitted.
        let good = node(
            "good",
            r#"{"ram_free_mb":7,"gpus":[{"index":0,"free_mb":1,"total_mb":3}]}"#,
            Some(true),
            0,
        );
        for bad in [
            r#"{"gpus":[{"index":0,"free_mb":"5","total_mb":10}]}"#,
            r#"{"gpus":[{"index":0,"free_mb":null,"total_mb":10}]}"#,
            r#"{"gpus":[{"index":0,"total_mb":10}]}"#,
            r#"{"gpus":[{"index":0,"free_mb":1}]}"#,
            r#"{"gpus":[{"free_mb":1,"total_mb":10,"temp_c":50}]}"#,
            r#"{"gpus":[{"index":0,"free_mb":true,"total_mb":3,"power_draw_w":5}]}"#,
            r#"{"gpus":"ab"}"#,
            r#"{"gpus":5}"#,
            r#"{"gpus":[5]}"#,
            r#"[1,2]"#,
            r#""str""#,
        ] {
            let text = render(&[good.clone(), node("n", bad, None, 0)], 90).unwrap();
            let lines = series(&text);
            for expected in [
                "witchgrid_nodes_total 2",
                "witchgrid_node_up{node=\"n\"} 1",
                "witchgrid_node_last_seen_seconds{node=\"n\"} 0",
                "witchgrid_node_ram_free_mb{node=\"good\"} 7",
                "witchgrid_gpu_free_mb{node=\"good\",gpu=\"0\"} 1",
                "witchgrid_gpu_total_mb{node=\"good\",gpu=\"0\"} 3",
                "witchgrid_gpu_used_mb{node=\"good\",gpu=\"0\"} 2",
            ] {
                assert!(
                    lines.contains(&expected),
                    "{bad}: {expected} missing from\n{text}"
                );
            }
            assert!(!text.contains("gpu{node=\"n\""), "{bad}");
            assert!(!text.contains("{node=\"n\",gpu="), "{bad}: {text}");
            assert_exposition(&text);
        }
        // A bad entry next to good ones on the same node: only it is skipped.
        let mixed = node(
            "m",
            r#"{"gpus":[{"index":0,"free_mb":1,"total_mb":3,"temp_c":40},{"index":1,"total_mb":4,"temp_c":41},
                        {"index":2,"free_mb":2,"total_mb":5}]}"#,
            None,
            0,
        );
        let text = render(&[mixed], 90).unwrap();
        assert!(text.contains("witchgrid_gpu_used_mb{node=\"m\",gpu=\"0\"} 2\n"));
        assert!(text.contains("witchgrid_gpu_used_mb{node=\"m\",gpu=\"2\"} 3\n"));
        assert!(text.contains("witchgrid_gpu_temp_celsius{node=\"m\",gpu=\"0\"} 40\n"));
        assert!(!text.contains("gpu=\"1\""), "{text}");
        assert_exposition(&text);
    }

    /// Every line is a `# HELP`/`# TYPE` comment or `name{labels} value`,
    /// and every series follows its own TYPE line.
    fn assert_exposition(text: &str) {
        assert!(text.ends_with('\n'));
        let mut current = "";
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                current = rest.split(' ').next().unwrap();
                assert!(rest.ends_with(" gauge"), "{line}");
            } else if !line.starts_with("# HELP ") {
                let name = line.split(['{', ' ']).next().unwrap();
                assert_eq!(name, current, "{line}");
                let value = line.rsplit_once(' ').map(|(_, v)| v);
                assert!(value.is_some_and(|v| !v.is_empty()), "{line}");
            }
        }
    }

    #[test]
    fn non_numeric_and_non_finite_samples_are_omitted() {
        // C63: each bad sample is omitted on its own; the node's and GPU's
        // other samples and the other nodes' series are emitted.
        let bad = node(
            "bad",
            r#"{"ram_free_mb":"1024","ram_total_mb":true,"cpu_cores":null,"cpu_temp_c":[50],
                "gpus":[{"index":0,"free_mb":1,"total_mb":3,"power_draw_w":"120W","temp_c":{"c":1}},
                        {"index":1,"free_mb":2,"total_mb":4,"power_draw_w":75.5,"temp_c":false}]}"#,
            Some(true),
            0,
        );
        let good = node(
            "good",
            r#"{"ram_free_mb":7,"ram_total_mb":8,"cpu_cores":2,"cpu_temp_c":40.5,
                "gpus":[{"index":0,"free_mb":1,"total_mb":3,"power_draw_w":10,"temp_c":30}]}"#,
            None,
            0,
        );
        let text = render(&[bad, good], 90).unwrap();
        let lines = series(&text);
        assert_eq!(
            lines,
            [
                BUILD_INFO,
                "witchgrid_up 1",
                "witchgrid_nodes_total 2",
                "witchgrid_node_up{node=\"bad\"} 1",
                "witchgrid_node_up{node=\"good\"} 1",
                "witchgrid_node_last_seen_seconds{node=\"bad\"} 0",
                "witchgrid_node_last_seen_seconds{node=\"good\"} 0",
                "witchgrid_node_auto_restart{node=\"bad\"} 1",
                "witchgrid_node_cpu_cores{node=\"good\"} 2",
                "witchgrid_node_ram_free_mb{node=\"good\"} 7",
                "witchgrid_node_ram_total_mb{node=\"good\"} 8",
                "witchgrid_gpu_free_mb{node=\"bad\",gpu=\"0\"} 1",
                "witchgrid_gpu_free_mb{node=\"bad\",gpu=\"1\"} 2",
                "witchgrid_gpu_free_mb{node=\"good\",gpu=\"0\"} 1",
                "witchgrid_gpu_total_mb{node=\"bad\",gpu=\"0\"} 3",
                "witchgrid_gpu_total_mb{node=\"bad\",gpu=\"1\"} 4",
                "witchgrid_gpu_total_mb{node=\"good\",gpu=\"0\"} 3",
                "witchgrid_gpu_used_mb{node=\"bad\",gpu=\"0\"} 2",
                "witchgrid_gpu_used_mb{node=\"bad\",gpu=\"1\"} 2",
                "witchgrid_gpu_used_mb{node=\"good\",gpu=\"0\"} 2",
                "witchgrid_gpu_power_watts{node=\"bad\",gpu=\"1\"} 75.5",
                "witchgrid_gpu_power_watts{node=\"good\",gpu=\"0\"} 10",
                "witchgrid_gpu_temp_celsius{node=\"good\",gpu=\"0\"} 30",
                "witchgrid_node_cpu_temp_celsius{node=\"good\"} 40.5",
            ]
        );
        assert_exposition(&text);
        // Non-finite floats (an overflowed report, or a subtraction that
        // overflows) are never printed as `inf`/`NaN`.
        let mut huge = node("huge", r#"{"gpus":[{"index":0}]}"#, None, 0);
        huge.hardware = HValue::Obj(vec![
            ("ram_free_mb".into(), HValue::Float(f64::INFINITY)),
            ("cpu_temp_c".into(), HValue::Float(f64::NAN)),
            (
                "gpus".into(),
                HValue::Arr(vec![HValue::Obj(vec![
                    ("index".into(), HValue::Int(0)),
                    ("free_mb".into(), HValue::Float(-f64::MAX)),
                    ("total_mb".into(), HValue::Float(f64::MAX)),
                    ("temp_c".into(), HValue::Float(f64::NEG_INFINITY)),
                ])]),
            ),
        ]);
        let text = render(&[huge], 90).unwrap();
        for line in series(&text) {
            let value = line.rsplit_once(' ').unwrap().1;
            assert!(value.parse::<f64>().unwrap().is_finite(), "{line}");
        }
        assert!(!text.contains("witchgrid_gpu_used_mb{"), "{text}");
        assert!(!text.contains("witchgrid_gpu_total_mb{"), "{text}");
        assert!(!text.contains("witchgrid_gpu_free_mb{"), "{text}");
        assert!(!text.contains("witchgrid_node_ram_free_mb{"), "{text}");
        assert_exposition(&text);
    }

    #[test]
    fn unparsable_stored_hardware_reads_as_no_report() {
        // C64: the release answers 500 for the whole scrape.
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "create table nodes (node_id text, hardware_json text, auto_restart integer, \
             last_seen_at text, registered_at text);
             insert into nodes values ('bad', 'not json', 1, datetime('now'), '2000-01-02');
             insert into nodes values ('null', null, null, datetime('now'), '2000-01-01');
             insert into nodes values ('good', '{\"ram_free_mb\":5}', 0, datetime('now'), '2000-01-03');",
        )
        .unwrap();
        let rows = dashboard_nodes(&db).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].hardware, HValue::Null);
        assert_eq!(rows[2].hardware, HValue::Null);
        let text = render(&rows, 90).unwrap();
        assert!(text.contains("witchgrid_node_ram_free_mb{node=\"good\"} 5\n"));
        assert!(text.contains("witchgrid_node_up{node=\"bad\"} 1\n"));
        assert!(text.contains("witchgrid_node_auto_restart{node=\"bad\"} 1\n"));
        assert!(text.contains("witchgrid_node_up{node=\"null\"} 1\n"));
        assert_exposition(&text);
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(label_value("n1-gpu_box.lan"), "n1-gpu_box.lan");
        assert_eq!(label_value("q\"x"), "q\\\"x");
        assert_eq!(label_value("a\\b\nc"), "a\\\\b\\nc");
        let text = render(&[node("q\"}\nfake 1", "{}", None, 0)], 90).unwrap();
        assert!(text.contains("witchgrid_node_up{node=\"q\\\"}\\nfake 1\"} 1\n"));
        assert!(!text.lines().any(|l| l.starts_with("fake")));
    }
}
