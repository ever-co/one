//! An inventory as text for a terminal.

use std::fmt::Write as _;

use ever_one_discovery_api::inventory::{Inventory, Item, ProbeStatus};
use ever_one_discovery_api::{ItemKinds, kinds};
use serde_json::Value;

/// The order groups are printed in; kinds that are not listed follow, by id.
const ORDER: &[&str] = &[
    kinds::STACK,
    kinds::CONTAINER,
    kinds::UNIT,
    kinds::PROCESS,
    kinds::DATABASE,
    kinds::SITE,
    kinds::CERTIFICATE,
    kinds::SCHEDULE,
    kinds::LISTENER,
    kinds::VOLUME,
    kinds::NETWORK,
];

/// The widest a cell is printed.
const CELL: usize = 48;

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn short(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Object(map) => {
                    // A published port, a listen address: the two numbers a person wants.
                    match (map.get("host"), map.get("container"), map.get("port")) {
                        (Some(host), Some(inside), _) => format!("{host}→{inside}"),
                        (_, _, Some(port)) => port.to_string(),
                        _ => map
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("…")
                            .to_owned(),
                    }
                }
                other => short(other),
            })
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn what(item: &Item) -> String {
    item.role.as_ref().map_or_else(String::new, |role| {
        let mut text = role.product.clone().unwrap_or_else(|| role.class.clone());
        if let Some(version) = &role.version {
            text.push(' ');
            text.push_str(version);
        }
        text
    })
}

/// One group of the table: the title with the count, then a row per item with its state, name,
/// what it is, the facts named in `summary`, and its notes after a `!`.
fn group(out: &mut String, title: &str, summary: &[&str], rows: &[&Item]) {
    let _ = writeln!(out, "{title} ({})", rows.len());
    let cells: Vec<[String; 5]> = rows
        .iter()
        .map(|item| {
            let details = summary
                .iter()
                .filter_map(|name| item.attrs.get(*name).map(short))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("  ");
            let notes = item
                .notes
                .iter()
                .map(|note| note.code.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            [
                item.state.as_str().to_owned(),
                clip(&item.name, CELL),
                clip(&what(item), 24),
                clip(&details, CELL),
                notes,
            ]
        })
        .collect();
    let width = |column: usize| {
        cells
            .iter()
            .map(|row| row.get(column).map_or(0, |cell| cell.chars().count()))
            .max()
            .unwrap_or(0)
    };
    let widths = [width(0), width(1), width(2), width(3)];
    for row in &cells {
        out.push(' ');
        for (column, cell) in row.iter().enumerate() {
            match widths.get(column) {
                Some(width) => {
                    let _ = write!(out, " {cell:<width$}");
                }
                None if !cell.is_empty() => {
                    let _ = write!(out, "  ! {cell}");
                }
                None => {}
            }
        }
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('\n');
    }
    out.push('\n');
}

/// `inventory` as a table: one group per kind (the title, then a row per item with its state,
/// name, what it is, the kind's summary facts and its notes), then one line per probe that did
/// not simply succeed. Kinds registered in `kinds` give the titles and the summary facts.
#[must_use]
pub fn table(inventory: &Inventory, kinds: &ItemKinds) -> String {
    let mut out = String::new();
    let mut ids: Vec<&str> = ORDER.to_vec();
    let mut others: Vec<&str> = inventory
        .items
        .iter()
        .map(|item| item.kind.as_str())
        .filter(|kind| !ORDER.contains(kind))
        .collect();
    others.sort_unstable();
    others.dedup();
    ids.extend(others);

    for id in ids {
        let rows: Vec<&Item> = inventory.of_kind(id).collect();
        if rows.is_empty() {
            continue;
        }
        let spec = kinds.get(id);
        let title = spec.map_or(id, |spec| spec.plural);
        let summary = spec.map(|spec| spec.summary).unwrap_or_default();
        group(&mut out, title, summary, &rows);
    }

    let troubled: Vec<_> = inventory
        .probes
        .iter()
        .filter(|report| !matches!(report.status, ProbeStatus::Ok))
        .collect();
    for report in troubled {
        let status = match report.status {
            ProbeStatus::Ok => "ok",
            ProbeStatus::Skipped => "skipped",
            ProbeStatus::Failed => "failed",
            ProbeStatus::TimedOut => "timed out",
        };
        let note = report.note.as_deref().unwrap_or("");
        let _ = writeln!(
            out,
            "probe {}: {status}{}{note}",
            report.id,
            if note.is_empty() { "" } else { ": " }
        );
    }
    let _ = writeln!(
        out,
        "{} items in {} ms{}",
        inventory.items.len(),
        inventory.took_ms,
        if inventory.truncated {
            " (more were found than are listed)"
        } else {
            ""
        }
    );
    out
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::{
        Inventory, Item, Level, Note, ProbeReport, ProbeStatus, Role, State,
    };
    use ever_one_discovery_api::{ItemKinds, kinds};
    use serde_json::json;

    use super::table;

    #[test]
    fn a_table_groups_by_kind_and_says_what_matters() {
        let mut db = Item::new(kinds::CONTAINER, "shop-db-1", "shop-db-1")
            .in_state(State::Running)
            .attr("image", "postgres:16")
            .attr("ports", json!([{"host": 5432, "container": 5432}]));
        db.role = Some(Role {
            class: "database".into(),
            product: Some("postgres".into()),
            version: Some("16".into()),
            confidence: 95,
        });
        db.note(Note::new("port.public", Level::Critical));
        let inventory = Inventory::assemble(
            0,
            12,
            vec![ProbeReport {
                id: "sites.nginx".into(),
                version: 1,
                status: ProbeStatus::Skipped,
                items: 0,
                took_ms: 0,
                note: Some("no nginx configuration on this host".into()),
            }],
            vec![
                db,
                Item::new(kinds::UNIT, "shop.service", "shop")
                    .in_state(State::Stopped)
                    .attr("exec", "/srv/shop/run"),
                Item::new("k8s.workload", "default/api", "api"),
            ],
        );
        let text = table(&inventory, &ItemKinds::new());
        let expected = "\
Containers (1)
  running shop-db-1 postgres 16 postgres:16  5432→5432  ! port.public

Services (1)
  stopped shop  /srv/shop/run

k8s.workload (1)
  unknown api

probe sites.nginx: skipped: no nginx configuration on this host
3 items in 12 ms
";
        assert_eq!(text, expected);
    }
}
