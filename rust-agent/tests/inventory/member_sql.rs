use super::write_callback::effect_case;
use super::*;
use rusqlite::{Connection, params};
use witchgrid_rust_agent::inventory::binary_compose::{
    MemberEffectsCandidate, MemberQueryRow, compose_ordered_inventory_with_members,
    select_member_rows,
};

// The selected columns follow services.hml::init_services_schema (v0.9.7).
const SCHEMA: &str = "create table services (
    share_key text, share_role text, state text not null default 'running',
    profile text not null, profile_json text
)";

type StoredRow = (
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);
type SelectedRow = (String, Option<String>);

#[derive(Deserialize)]
struct Fixture {
    rows: Vec<StoredRow>,
    cases: Vec<SqlCase>,
}

#[derive(Deserialize)]
struct SqlCase {
    name: String,
    key: Option<String>,
    expected: Vec<SelectedRow>,
}

fn sentinel(text: Option<&str>) -> String {
    text.and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|value| !value.is_null())
        .map_or_else(String::new, |value| {
            format!("fp-{}", value["binary"].as_str().unwrap())
        })
}

// Check ascending profile order before comparing the multiset within ties.
// Neither the query nor the schema specifies a secondary ordering.
fn canonical_rows(mut rows: Vec<SelectedRow>) -> Vec<SelectedRow> {
    assert!(rows.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    rows.sort();
    rows
}

fn canonical_measurement(mut measurement: Value) -> Value {
    let members = measurement["services"][1]["members"]
        .as_array_mut()
        .unwrap();
    let names: Vec<_> = members
        .iter()
        .map(|row| row["profile"].as_str().unwrap())
        .collect();
    assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
    members.sort_by(|a, b| {
        (a["profile"].as_str(), a["fp"].as_str()).cmp(&(b["profile"].as_str(), b["fp"].as_str()))
    });
    measurement
}

fn check_sql(observed: Option<BTreeMap<String, Value>>) {
    let fixture: Fixture =
        serde_json::from_str(include_str!("../fixtures/inventory_member_sql_cases.json")).unwrap();
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    for (key, role, state, profile, text) in &fixture.rows {
        db.execute(
            "insert into services values (?, ?, ?, ?, ?)",
            params![key, role, state, profile, text],
        )
        .unwrap();
    }
    if let Some(source) = &observed {
        assert_eq!(source.len(), fixture.cases.len());
        let version: String = db
            .query_row("select sqlite_version()", [], |row| row.get(0))
            .unwrap();
        eprintln!("Rust SQLite version: {version}");
    }
    for sql_case in fixture.cases {
        let mut case = effect_case("success");
        case.services[1].row.share_key = sql_case.key.clone();
        case.services[1].members[0].fp = "poisoned fingerprint".into();
        let supplied_members: Vec<_> = case
            .services
            .iter()
            .map(|service| {
                service
                    .members
                    .iter()
                    .map(|member| MeasurementMember {
                        profile: &member.profile,
                        fp: &member.fp,
                    })
                    .collect()
            })
            .collect();
        let calls = RefCell::new(Vec::new());
        let mut candidates: Vec<_> = prepare_candidates(&case, &supplied_members, &calls)
            .into_iter()
            .zip(&case.services)
            .map(|(candidate, service)| MemberEffectsCandidate {
                candidate,
                share_key: service.row.share_key.as_deref(),
            })
            .collect();
        let apps: Vec<_> = case
            .apps
            .iter()
            .map(|app| ComputeApp {
                pid: app.pid,
                gpu_index: app.gpu_index,
                used_mb: app.used_mb,
            })
            .collect();
        let mut selected = Vec::new();
        let mut fingerprinted = Vec::new();
        let mut writes = Vec::new();
        let mut queries = Vec::new();
        let actual = compose_ordered_inventory_with_members(
            &case.measured_at,
            &mut candidates,
            &apps,
            None,
            case.agent_pid,
            &case.table,
            (
                |_, _: &str, _: &str, id: &str| {
                    writes.push(id.to_owned());
                    Ok(())
                },
                |_, _: &MeasurementMetadata<'_>, text: Option<&str>| Ok(sentinel(text)),
                |index, key: Option<&str>| {
                    queries.push((index, key.map(str::to_owned)));
                    let rows = select_member_rows(&db, key).map_err(|error| error.to_string())?;
                    selected.extend(
                        rows.iter()
                            .map(|row| (row.profile.clone(), row.profile_json.clone())),
                    );
                    Ok(rows)
                },
                |index, member_index, row: &MemberQueryRow| {
                    assert_eq!(index, 1);
                    assert_eq!(member_index, fingerprinted.len());
                    fingerprinted.push((row.profile.clone(), row.profile_json.clone()));
                    Ok(sentinel(row.profile_json.as_deref()))
                },
            ),
        )
        .unwrap();
        assert_eq!(writes, ["ordinary", "server", "later"]);
        assert_eq!(queries, [(1, sql_case.key.clone())]);
        assert_eq!(selected, fingerprinted, "{}", sql_case.name);
        let expected_members: Vec<_> = selected
            .iter()
            .map(|(profile, text)| json!({"profile":profile, "fp":sentinel(text.as_deref())}))
            .collect();
        assert_eq!(actual["services"][1]["members"], json!(expected_members));
        let canonical = canonical_rows(selected);
        assert_eq!(canonical, sql_case.expected, "{}", sql_case.name);
        if let Some(source) = &observed {
            let source = &source[&sql_case.name];
            let source_rows: Vec<SelectedRow> =
                serde_json::from_value(source["selected"].clone()).unwrap();
            assert_eq!(canonical, canonical_rows(source_rows), "{}", sql_case.name);
            assert_eq!(json!(writes), source["writes"], "{}", sql_case.name);
            assert_eq!(
                canonical_measurement(actual),
                canonical_measurement(source["measurement"].clone()),
                "{}",
                sql_case.name
            );
        }
    }
}

#[test]
fn measurement_member_sql_samples() {
    check_sql(None);
    assert!(select_member_rows(&Connection::open_in_memory().unwrap(), Some("shared")).is_err());
}

#[test]
#[ignore = "replay supplies fresh pinned Hemlock SQLite observations"]
fn measurement_member_sql_matches_pinned_source() {
    check_sql(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
