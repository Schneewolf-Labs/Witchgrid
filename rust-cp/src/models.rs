//! Fleet model views and distribution, following v0.9.7 `cp/cp.hml`
//! (`aggregated_capabilities`, `handle_list_capabilities`,
//! `catalog_grouped`, `handle_list_catalog`, `handle_distribute`,
//! `aggregated_transfers`, `handle_list_transfers`).
//!
//! The two fan-outs ask every agent in `list_all_agents` order with
//! `cp_get` (60 s). The release asks one agent at a time; Rust asks them
//! concurrently and merges in the same order (observed difference 5).
//! A failed, non-2xx or unparsable answer drops that node silently.

use std::sync::Arc;

use serde_json::Value;

use crate::App;
use crate::hf::{
    ALIAS_ERROR, agent_for, error, no_target_agent, tag_pull_reply, target_unreachable,
};
use crate::hjson::{self, HValue};
use crate::hrt::{self, Item};
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};
use crate::registry::list_all_agents;
use crate::rpc;
use crate::settings::sql_value;

/// `cp_get(<agent><suffix>)` on every fresh agent, concurrently; the
/// results come back in `list_all_agents` order.
async fn fan_out(app: &Arc<App>, suffix: &str) -> HResult<Vec<(Value, Option<String>)>> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{url}{suffix}");
        tasks.spawn(async move { (index, rpc::get(&app, &url).await) });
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

/// `aggregated_capabilities`: `{node_id: <agent /capabilities>}`.
pub async fn aggregated_capabilities(app: &Arc<App>) -> HResult<HValue> {
    let mut out = HValue::Obj(Vec::new());
    for (node, body) in fan_out(app, "/capabilities").await? {
        if let Some(parsed) = body.and_then(|b| hjson::parse_str(&b).ok()) {
            out.set(&crate::hval::concat(&node), parsed)
                .map_err(Internal)?;
        }
    }
    Ok(out)
}

/// `GET /api/capabilities`.
pub async fn list_capabilities(app: &Arc<App>) -> HResult<Reply> {
    let out = aggregated_capabilities(app).await?;
    Ok(Reply::json(200, out.stringify()).header("content-type", "application/json"))
}

/// Merge one agent's `/models/transfers` answer, tagging each entry with
/// `node_id`. Like the release's per-node `try`, a failure part way keeps
/// the entries already merged and drops the rest of that node. A JSON
/// string answer iterates as characters: the assignment into each is
/// ignored and they are merged as they are (see [`list_transfers`]).
pub fn merge_transfers(merged: &mut Vec<Item>, node_id: &HValue, body: &str) {
    let Ok(entries) = hjson::parse_str(body) else {
        return;
    };
    let Ok(items) = hrt::for_in(&entries) else {
        return;
    };
    for item in items {
        let item = match item {
            Item::Value(mut entry) => {
                if entry.set("node_id", node_id.clone()).is_err() {
                    return;
                }
                Item::Value(entry)
            }
            rune @ Item::Rune(_) => rune,
        };
        merged.push(item);
    }
}

/// `aggregated_transfers`.
pub async fn aggregated_transfers(app: &Arc<App>) -> HResult<Vec<Item>> {
    let mut merged = Vec::new();
    for (node, body) in fan_out(app, "/models/transfers").await? {
        if let Some(body) = body {
            merge_transfers(&mut merged, &HValue::from_serde(&node), &body);
        }
    }
    Ok(merged)
}

/// Serialize merged transfers. A merged character cannot be serialized:
/// the release's `stringify` throws and the request answers 500.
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

/// `GET /api/transfers`.
pub async fn list_transfers(app: &Arc<App>) -> HResult<Reply> {
    let merged = aggregated_transfers(app).await?;
    Ok(Reply::json(200, stringify_transfers(merged)?))
}

/// `catalog_grouped`: one entry per alias (first node's metadata), each
/// listing every node that has it, ordered by alias then node.
pub fn catalog_grouped(db: &rusqlite::Connection) -> HResult<HValue> {
    let mut statement = db.prepare(
        "select alias, node_id, path, size_mb, architecture, \
         claimed_context, general_name, source_url \
         from node_models order by alias asc, node_id asc",
    )?;
    let rows = statement
        .query_map([], |row| {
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

/// `GET /api/catalog`.
pub fn list_catalog(app: &Arc<App>) -> HResult<Reply> {
    let out = catalog_grouped(&app.db())?;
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
    let Some(target_url) = agent_for(app, target_node)? else {
        return Ok(no_target_agent(target_node));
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
    fn transfers_merge_tags_and_partial_failures() {
        let mut merged = Vec::new();
        let node = HValue::Str("n1".into());
        merge_transfers(
            &mut merged,
            &node,
            r#"[{"id":"t1"},{"id":"t2","node_id":"x"}]"#,
        );
        merge_transfers(&mut merged, &node, "not json");
        merge_transfers(&mut merged, &node, r#"[{"id":"t3"},"s",{"id":"t4"}]"#);
        merge_transfers(&mut merged, &node, "5");
        merge_transfers(&mut merged, &node, r#"[7]"#);
        merge_transfers(
            &mut merged,
            &node,
            r#"{"k":{"id":"t5"},"s":"x","z":{"id":"t6"}}"#,
        );
        assert_eq!(
            stringify_transfers(merged).unwrap(),
            r#"[{"id":"t1","node_id":"n1"},{"id":"t2","node_id":"n1"},{"id":"t3","node_id":"n1"},7,{"id":"t5","node_id":"n1"}]"#
        );
        let mut runes = Vec::new();
        merge_transfers(&mut runes, &node, r#""ab""#);
        assert_eq!(runes.len(), 2);
        assert!(stringify_transfers(runes).is_err());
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
