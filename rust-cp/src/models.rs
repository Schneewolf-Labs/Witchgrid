//! Fleet model views and distribution, following v0.9.7 `cp/cp.hml`
//! (`aggregated_capabilities`, `handle_list_capabilities`,
//! `catalog_grouped`, `handle_list_catalog`, `handle_distribute`,
//! `aggregated_transfers`, `handle_list_transfers`).
//!
//! The two fan-outs ask every agent in `list_all_agents` order with
//! `cp_get` (60 s) for the API routes; the `/ui/capabilities` and
//! `/ui/transfers` fragments use the 3 s / 6 s dashboard budget instead
//! (C92, [`Budget`]), so one slow agent cannot hold a polled fragment. The release asks one agent at a time; Rust asks them
//! concurrently and merges in the same order (observed difference 5).
//! A failed, non-2xx or unparsable answer drops that node from the body,
//! as in the release; Rust also names it in an `x-witchgrid-unreachable`
//! header (C75, #54), the marker v0.9.7's own `GET /services` uses.

use std::sync::Arc;

use serde_json::Value;

use crate::App;
use crate::hf::{ALIAS_ERROR, error, pull_target, tag_pull_reply, target_unreachable};
use crate::hjson::{self, HValue};
use crate::hrt::{self, Item};
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};
use crate::registry::list_all_agents;
use crate::rpc;
use crate::settings::sql_value;

/// How long a fan-out waits for each agent (C92).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// `cp_get` (60 s): the API routes (`GET /api/transfers`,
    /// `GET /api/capabilities`).
    Api,
    /// `cp_get_fast` (3 s connect, 6 s total): polled dashboard fragments.
    /// v0.9.7 used `cp_get` for `/ui/transfers` and `/ui/capabilities`.
    Dashboard,
}

impl Budget {
    pub fn timeouts(self) -> crate::client::Timeouts {
        match self {
            Budget::Api => crate::client::AGENT_RPC,
            Budget::Dashboard => crate::client::FAST,
        }
    }
}

/// The budget [`list_transfers`] and [`list_capabilities`] fan out with.
pub const API_BUDGET: Budget = Budget::Api;

/// A `GET <agent><suffix>` on every fresh agent within `budget`,
/// concurrently; the results come back in `list_all_agents` order. `None`:
/// the agent could not be asked, timed out or answered non-2xx.
async fn fan_out(
    app: &Arc<App>,
    suffix: &str,
    budget: Budget,
) -> HResult<Vec<(Value, Option<String>)>> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{url}{suffix}");
        tasks.spawn(async move { (index, rpc::get_with(&app, &url, budget.timeouts()).await) });
    }
    let mut bodies: Vec<Option<String>> = vec![None; agents.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, Ok(response))) = joined
            && rpc::is_2xx(&response)
            && let Some(slot) = bodies.get_mut(index)
        {
            *slot = Some(response.body);
        }
    }
    Ok(agents
        .into_iter()
        .map(|(node, _)| node)
        .zip(bodies)
        .collect())
}

/// The `x-witchgrid-unreachable` value naming the nodes whose answer was
/// not used (C75, #54): node ids joined with `,` as on `GET /services`,
/// each with `%`, `,` and any byte outside visible ASCII percent-encoded so
/// the list stays one valid header value. `None` when every node answered.
pub fn unreachable_header(nodes: &[Value]) -> Option<String> {
    if nodes.is_empty() {
        return None;
    }
    let encoded: Vec<String> = nodes
        .iter()
        .map(|node| {
            let mut out = String::new();
            for byte in crate::hval::concat(node).bytes() {
                if byte.is_ascii_graphic() && byte != b',' && byte != b'%' {
                    out.push(char::from(byte));
                } else {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
            out
        })
        .collect();
    Some(encoded.join(","))
}

fn with_unreachable(reply: Reply, failed: &[Value]) -> Reply {
    match unreachable_header(failed) {
        Some(value) => reply.header("x-witchgrid-unreachable", value),
        None => reply,
    }
}

/// `aggregated_capabilities`: `{node_id: <agent /capabilities>}`, and the
/// nodes left out (no answer, non-2xx or not JSON).
pub async fn aggregated_capabilities(
    app: &Arc<App>,
    budget: Budget,
) -> HResult<(HValue, Vec<Value>)> {
    let mut out = HValue::Obj(Vec::new());
    let mut failed = Vec::new();
    for (node, body) in fan_out(app, "/capabilities", budget).await? {
        match body.and_then(|b| hjson::parse_str(&b).ok()) {
            Some(parsed) => out
                .set(&crate::hval::concat(&node), parsed)
                .map_err(Internal)?,
            None => failed.push(node),
        }
    }
    Ok((out, failed))
}

/// `GET /api/capabilities`. The body is v0.9.7's object keyed by node id
/// (the dashboard iterates its keys as nodes, so the failed nodes go in the
/// header, not in a sibling key).
pub async fn list_capabilities(app: &Arc<App>) -> HResult<Reply> {
    let (out, failed) = aggregated_capabilities(app, API_BUDGET).await?;
    let reply = Reply::json(200, out.stringify()).header("content-type", "application/json");
    Ok(with_unreachable(reply, &failed))
}

/// Merge one agent's `/models/transfers` answer, tagging each entry with
/// `node_id` (C75, #54). An answer that is not a JSON array is that node
/// failing (`false`, nothing merged): v0.9.7 iterates an object's values
/// and a string's characters, which it then cannot serialize (500).
/// Elements that are not objects are skipped and the rest kept: v0.9.7
/// drops everything after the first string or `null` element.
pub fn merge_transfers(merged: &mut Vec<Item>, node_id: &HValue, body: &str) -> bool {
    let Ok(HValue::Arr(entries)) = hjson::parse_str(body) else {
        return false;
    };
    for mut entry in entries {
        if matches!(entry, HValue::Obj(_)) && entry.set("node_id", node_id.clone()).is_ok() {
            merged.push(Item::Value(entry));
        }
    }
    true
}

/// `aggregated_transfers`, and the nodes whose answer was not used (a
/// timeout within `budget` counts as no answer).
pub async fn aggregated_transfers(
    app: &Arc<App>,
    budget: Budget,
) -> HResult<(Vec<Item>, Vec<Value>)> {
    let mut merged = Vec::new();
    let mut failed = Vec::new();
    for (node, body) in fan_out(app, "/models/transfers", budget).await? {
        let merged_ok = body
            .is_some_and(|body| merge_transfers(&mut merged, &HValue::from_serde(&node), &body));
        if !merged_ok {
            failed.push(node);
        }
    }
    Ok((merged, failed))
}

/// Serialize merged transfers (every entry is an object since C75).
pub fn stringify_transfers(merged: Vec<Item>) -> HResult<String> {
    let mut values = Vec::with_capacity(merged.len());
    for item in merged {
        match item {
            Item::Value(value) => values.push(value),
            Item::Rune(_) => {
                return Err(Internal(
                    "JSON stringify error: Cannot serialize value of this type".into(),
                ));
            }
        }
    }
    Ok(HValue::Arr(values).stringify())
}

/// `GET /api/transfers`: v0.9.7's bare array (clients iterate it), failed
/// nodes in the header.
pub async fn list_transfers(app: &Arc<App>) -> HResult<Reply> {
    let (merged, failed) = aggregated_transfers(app, API_BUDGET).await?;
    Ok(with_unreachable(
        Reply::json(200, stringify_transfers(merged)?),
        &failed,
    ))
}

/// `catalog_grouped`: one entry per alias (first node's metadata), each
/// listing every node that has it, ordered by alias then node. Every
/// `node_models` row (the `/ui/catalog` and `/ui/stats` fragments).
pub fn catalog_grouped(db: &rusqlite::Connection) -> HResult<HValue> {
    catalog_rows(db, None)
}

/// [`catalog_grouped`] over the nodes that can serve their models now
/// (C75, #56): an agent URL and a heartbeat within `stale_seconds`, the
/// window placement uses. Disabled and draining nodes stay listed: v0.9.7
/// documents that they still serve catalog blobs (they are peer sources
/// for `/models/distribute`), and the dashboard's catalog page offers its
/// per-node delete from `on_nodes` and leaves the nodes in it out of the
/// copy-to targets.
pub fn catalog_reachable(db: &rusqlite::Connection, stale_seconds: i64) -> HResult<HValue> {
    catalog_rows(db, Some(stale_seconds))
}

fn catalog_rows(db: &rusqlite::Connection, stale_seconds: Option<i64>) -> HResult<HValue> {
    let filter = if stale_seconds.is_some() {
        "where node_id in (select node_id from nodes where agent_url is not null \
         and last_seen_at > datetime('now', ?1)) "
    } else {
        ""
    };
    let mut statement = db.prepare(&format!(
        "select alias, node_id, path, size_mb, architecture, \
         claimed_context, general_name, source_url \
         from node_models {filter}order by alias asc, node_id asc"
    ))?;
    let params: Vec<String> = stale_seconds
        .map(|s| format!("-{s} seconds"))
        .into_iter()
        .collect();
    let rows = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            (0..8)
                .map(|i| row.get::<_, rusqlite::types::Value>(i).map(sql_value))
                .collect::<Result<Vec<_>, _>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut groups: Vec<(HValue, Vec<HValue>)> = Vec::new();
    let mut by_alias: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows {
        let [
            alias,
            node_id,
            path,
            size_mb,
            architecture,
            claimed_context,
            general_name,
            source_url,
        ] = <[HValue; 8]>::try_from(row).map_err(|_| Internal("node_models row shape".into()))?;
        let key = alias.concat_text();
        let index = match by_alias.get(&key) {
            Some(index) => *index,
            None => {
                let head = HValue::Obj(vec![
                    ("alias".into(), alias),
                    ("size_mb".into(), size_mb),
                    ("architecture".into(), architecture),
                    ("claimed_context".into(), claimed_context),
                    ("general_name".into(), general_name),
                    ("source_url".into(), source_url),
                ]);
                groups.push((head, Vec::new()));
                by_alias.insert(key, groups.len() - 1);
                groups.len() - 1
            }
        };
        if let Some((_, nodes)) = groups.get_mut(index) {
            nodes.push(HValue::Obj(vec![
                ("node_id".into(), node_id),
                ("path".into(), path),
            ]));
        }
    }
    let mut out = Vec::new();
    for (mut head, nodes) in groups {
        head.set("on_nodes", HValue::Arr(nodes)).map_err(Internal)?;
        out.push(head);
    }
    Ok(HValue::Arr(out))
}

/// `GET /api/catalog` (and MCP `list_catalog`): models on reachable nodes.
pub fn list_catalog(app: &Arc<App>) -> HResult<Reply> {
    let out = catalog_reachable(&app.db(), app.config.stale_node_seconds)?;
    Ok(Reply::json(200, out.stringify()))
}

/// The `/models/pull` body `handle_distribute` sends, or its error reply.
pub fn distribute_pull_body(
    alias: &str,
    source_kind: Option<&HValue>,
    sources: &Value,
) -> Result<HValue, Reply> {
    let list = |kind: &str| {
        sources
            .get(kind)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let (peer, hf) = (list("peer"), list("hf"));
    let with_sources = |text: String| {
        let mut fields = vec![("error".to_owned(), HValue::Str(text))];
        fields.push(("known_sources".into(), HValue::from_serde(sources)));
        Reply::json(422, HValue::Obj(fields).stringify())
    };
    let kind = source_kind.map(HValue::as_str);
    let wants_peer = kind == Some(Some("peer")) || (source_kind.is_none() && !peer.is_empty());
    if wants_peer {
        let Some(first) = peer.first() else {
            return Err(with_sources(format!("no peer source for alias '{alias}'")));
        };
        let url = first.get("blob_url").cloned().unwrap_or(Value::Null);
        return Ok(HValue::Obj(vec![
            ("alias".into(), HValue::Str(alias.to_owned())),
            (
                "source".into(),
                HValue::Obj(vec![
                    ("kind".into(), HValue::Str("peer".into())),
                    ("url".into(), HValue::from_serde(&url)),
                ]),
            ),
        ]));
    }
    if kind == Some(Some("huggingface")) || source_kind.is_none() {
        let Some(first) = hf.first() else {
            return Err(with_sources(format!(
                "no source available for alias '{alias}' (no peer has it on disk and no \
                 profile names an hf_source for this alias)"
            )));
        };
        let get = |k: &str| HValue::from_serde(first.get(k).unwrap_or(&Value::Null));
        return Ok(HValue::Obj(vec![
            ("alias".into(), HValue::Str(alias.to_owned())),
            (
                "source".into(),
                HValue::Obj(vec![
                    ("kind".into(), HValue::Str("huggingface".into())),
                    ("repo".into(), get("repo")),
                    ("file".into(), get("file")),
                ]),
            ),
        ]));
    }
    let shown = source_kind.map_or_else(String::new, HValue::concat_text);
    Err(error(
        400,
        &format!("unknown source_kind: {shown} (expected 'peer' or 'huggingface')"),
    ))
}

/// `POST /models/distribute {alias, target_node, source_kind?}`.
pub async fn distribute(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = hjson::parse_str(&req.body).map_err(Internal)?;
    let field = |key: &str| hrt::opt(&payload, key).map_err(Internal);
    let (alias, target_node) = (field("alias")?, field("target_node")?);
    let (Some(alias), Some(target_node)) = (alias, target_node) else {
        return Ok(error(400, "alias + target_node required"));
    };
    if !crate::hf::valid_pull_alias(Some(alias))? {
        return Ok(error(400, ALIAS_ERROR));
    }
    let target_url = match pull_target(app, target_node)? {
        Ok(url) => url,
        Err(reply) => return Ok(reply),
    };
    let alias_text = alias.as_str().unwrap_or_default().to_owned();
    let sources = crate::llama::known_sources_for(
        app,
        &app.db(),
        &Value::String(alias_text.clone()),
        Some(&target_node.to_serde()),
    )?;
    let pull_body = match distribute_pull_body(&alias_text, field("source_kind")?, &sources) {
        Ok(body) => body,
        Err(reply) => return Ok(reply),
    };
    let source = pull_body.get("source").cloned().unwrap_or(HValue::Null);
    Ok(
        match rpc::post_json(app, &format!("{target_url}/models/pull"), &pull_body).await {
            Ok(response) => tag_pull_reply(
                response,
                vec![("target_node", target_node.clone()), ("source", source)],
            ),
            Err(e) => target_unreachable(&e),
        },
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn api_routes_keep_the_long_budget_and_fragments_the_fast_one_c92() {
        use super::{API_BUDGET, Budget};
        use crate::client::{AGENT_RPC, FAST};
        assert_eq!(API_BUDGET, Budget::Api);
        assert_eq!(API_BUDGET.timeouts().total, AGENT_RPC.total);
        assert_eq!(API_BUDGET.timeouts().connect, AGENT_RPC.connect);
        assert_eq!(crate::ui::FAN_OUT_BUDGET, Budget::Dashboard);
        assert_eq!(Budget::Dashboard.timeouts().total, FAST.total);
        assert_eq!(Budget::Dashboard.timeouts().connect, FAST.connect);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_groups_by_alias_in_order() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        for (node, alias, path, size) in [
            ("n2", "b", "/m/b2.gguf", 20),
            ("n1", "b", "/m/b1.gguf", 21),
            ("n1", "a", "/m/a.gguf", 10),
        ] {
            db.execute(
                "insert into node_models (node_id, alias, path, size_mb, architecture) \
                 values (?, ?, ?, ?, 'llama')",
                (node, alias, path, size),
            )
            .unwrap();
        }
        assert_eq!(
            catalog_grouped(&db).unwrap().stringify(),
            r#"[{"alias":"a","size_mb":10,"architecture":"llama","claimed_context":null,"general_name":null,"source_url":null,"on_nodes":[{"node_id":"n1","path":"/m/a.gguf"}]},{"alias":"b","size_mb":21,"architecture":"llama","claimed_context":null,"general_name":null,"source_url":null,"on_nodes":[{"node_id":"n1","path":"/m/b1.gguf"},{"node_id":"n2","path":"/m/b2.gguf"}]}]"#
        );
    }

    #[test]
    fn transfers_merge_keeps_objects_and_fails_non_arrays_c75() {
        let mut merged = Vec::new();
        let node = HValue::Str("n1".into());
        assert!(merge_transfers(
            &mut merged,
            &node,
            r#"[{"id":"t1"},{"id":"t2","node_id":"x"}]"#,
        ));
        // Not JSON, and JSON that is not an array: the node failed.
        for body in [
            "not json",
            "5",
            "null",
            r#""ab""#,
            r#"{"k":{"id":"t5"},"s":"x"}"#,
        ] {
            assert!(!merge_transfers(&mut merged, &node, body), "{body}");
        }
        // Non-object elements are skipped; the objects after them are kept.
        assert!(merge_transfers(
            &mut merged,
            &node,
            r#"[{"id":"t3"},"s",null,7,[1],{"id":"t4"}]"#,
        ));
        assert!(merge_transfers(&mut merged, &node, "[]"));
        assert_eq!(
            stringify_transfers(merged).unwrap(),
            r#"[{"id":"t1","node_id":"n1"},{"id":"t2","node_id":"n1"},{"id":"t3","node_id":"n1"},{"id":"t4","node_id":"n1"}]"#
        );
    }

    #[test]
    fn unreachable_header_names_nodes_as_one_valid_value_c75() {
        assert_eq!(unreachable_header(&[]), None);
        assert_eq!(
            unreachable_header(&[json!("n1"), json!("gpu-box.lan")]).as_deref(),
            Some("n1,gpu-box.lan")
        );
        assert_eq!(
            unreachable_header(&[
                json!("a,b"),
                json!("50%"),
                json!("x y\r\n"),
                json!("é"),
                json!(5)
            ])
            .as_deref(),
            Some("a%2Cb,50%25,x%20y%0D%0A,%C3%A9,5")
        );
    }

    #[test]
    fn catalog_reachable_skips_stale_and_urlless_nodes_c75() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        for (node, url, seen, state) in [
            ("live", Some("http://l"), "-1 seconds", "active"),
            ("off", Some("http://d"), "-1 seconds", "disabled"),
            ("drain", Some("http://r"), "-1 seconds", "draining"),
            ("old", Some("http://o"), "-1 hours", "active"),
            ("nourl", None, "-1 seconds", "active"),
        ] {
            db.execute(
                "insert into nodes (node_id, hostname, role, hardware_json, agent_url, registered_at, \
                 last_seen_at, state) values (?1, ?1, 'gpu', '{}', ?2, datetime('now'), \
                 datetime('now', ?3), ?4)",
                (node, url, seen, state),
            )
            .unwrap();
        }
        for node in ["live", "off", "drain", "old", "nourl", "unregistered"] {
            db.execute(
                "insert into node_models (node_id, alias, path, size_mb) values (?1, 'm', ?1, 1)",
                [node],
            )
            .unwrap();
        }
        db.execute(
            "insert into node_models (node_id, alias, path, size_mb) values ('old', 'gone', 'g', 1)",
            [],
        )
        .unwrap();
        let on_nodes = |catalog: HValue| -> Vec<(String, Vec<String>)> {
            let Value::Array(entries) = catalog.to_serde() else {
                panic!()
            };
            entries
                .iter()
                .map(|e| {
                    let nodes = e["on_nodes"].as_array().unwrap();
                    (
                        e["alias"].as_str().unwrap().to_owned(),
                        nodes
                            .iter()
                            .map(|n| n["node_id"].as_str().unwrap().to_owned())
                            .collect(),
                    )
                })
                .collect()
        };
        assert_eq!(
            on_nodes(catalog_reachable(&db, 90).unwrap()),
            [(
                "m".to_owned(),
                vec!["drain".to_owned(), "live".into(), "off".into()]
            )]
        );
        // The fragments keep every row, as in v0.9.7.
        assert_eq!(on_nodes(catalog_grouped(&db).unwrap()).len(), 2);
    }

    #[test]
    fn distribute_source_selection() {
        let both = json!({"peer": [{"node_id": "p", "agent_url": "http://p", "blob_url": "http://p/models/a/blob"}],
                          "hf": [{"profile": "x", "repo": "o/n", "file": "f.gguf"}]});
        let none = json!({"peer": [], "hf": []});
        let hf_only =
            json!({"peer": [], "hf": [{"profile": "x", "repo": "o/n", "file": "f.gguf"}]});
        let body = |kind: Option<&HValue>, s: &Value| distribute_pull_body("a", kind, s);
        assert_eq!(
            body(None, &both).unwrap().stringify(),
            r#"{"alias":"a","source":{"kind":"peer","url":"http://p/models/a/blob"}}"#
        );
        assert_eq!(
            body(Some(&HValue::Str("huggingface".into())), &both)
                .unwrap()
                .stringify(),
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o/n","file":"f.gguf"}}"#
        );
        assert_eq!(
            body(None, &hf_only).unwrap().stringify(),
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o/n","file":"f.gguf"}}"#
        );
        assert_eq!(
            body(Some(&HValue::Str("peer".into())), &hf_only)
                .unwrap_err()
                .status,
            422
        );
        assert_eq!(body(None, &none).unwrap_err().status, 422);
        let bad = body(Some(&HValue::Int(5)), &both).unwrap_err();
        assert_eq!(
            (bad.status, bad.body.as_str()),
            (
                400,
                r#"{"error":"unknown source_kind: 5 (expected 'peer' or 'huggingface')"}"#
            )
        );
    }
}
