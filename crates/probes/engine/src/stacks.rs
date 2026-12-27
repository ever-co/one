//! The `stacks` refiner: one `stack` item per Compose project the containers belong to.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_discovery_api::inventory::{MAX_NAME, rel};
use ever_one_discovery_api::{Item, Refiner, State, kinds};
use serde_json::Value;

use crate::{cut, inner, put, upsert};

/// The refiner's id.
const ID: &str = "stacks";

/// Groups containers by their Compose project (the `compose.project` fact of the `engine`
/// probe's containers) into `stack` items, and links each member `part_of` → its stack.
///
/// A stack runs when every member runs, has failed when any member has, is stopped when none
/// runs, and otherwise runs with `degraded: true`. It is managed when every member is. Running
/// the refiner twice changes nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stacks;

impl Refiner for Stacks {
    fn id(&self) -> &'static str {
        ID
    }

    fn refine(&self, items: &mut Vec<Item>) {
        // project → member key → index, so members are visited in key order.
        let mut projects: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for (at, item) in items.iter().enumerate() {
            if item.kind != kinds::CONTAINER {
                continue;
            }
            if let Some(project) = inner(item, "compose", "project") {
                projects
                    .entry(project.to_owned())
                    .or_default()
                    .insert(item.key.clone(), at);
            }
        }
        for (project, members) in projects {
            let stack = stack(&project, members.values().filter_map(|at| items.get(*at)));
            for at in members.values() {
                if let Some(member) = items.get_mut(*at) {
                    member.add_link(rel::PART_OF, stack.key.clone());
                }
            }
            upsert(items, stack);
        }
    }
}

/// The stack of the Compose project `project` whose containers are `members`, in key order.
fn stack<'a>(project: &str, members: impl Iterator<Item = &'a Item>) -> Item {
    let mut services = BTreeSet::new();
    let mut working_dir = None;
    let mut config_files = None;
    let (mut count, mut running, mut failed) = (0_usize, 0_usize, 0_usize);
    let mut managed = true;
    let mut probe = String::new();
    for member in members {
        count += 1;
        if probe.is_empty() {
            probe.clone_from(&member.probe);
        }
        match member.state {
            State::Running => running += 1,
            State::Failed => failed += 1,
            State::Stopped | State::Unknown => {}
        }
        managed &= member.managed;
        if let Some(service) = inner(member, "compose", "service") {
            services.insert(service.to_owned());
        }
        if working_dir.is_none() {
            working_dir = inner(member, "compose", "working_dir").map(str::to_owned);
        }
        if config_files.is_none() {
            config_files = member
                .attrs
                .get("compose")
                .and_then(|compose| compose.get("config_files"))
                .filter(|files| files.as_array().is_some_and(|files| !files.is_empty()))
                .cloned();
        }
    }
    let (state, degraded) = if running == count {
        (State::Running, false)
    } else if failed > 0 {
        (State::Failed, false)
    } else if running == 0 {
        (State::Stopped, false)
    } else {
        (State::Running, true)
    };
    let mut item = Item::new(kinds::STACK, project, cut(project, MAX_NAME)).in_state(state);
    // The stack is aged by the report of the probe its containers came from: a refiner has no
    // report of its own, so a stack stamped with the refiner's id would never go gone.
    item.probe = if probe.is_empty() {
        crate::containers::ID.to_owned()
    } else {
        probe
    };
    ID.clone_into(&mut item.refined_by);
    item.managed = managed && count > 0;
    let services: Vec<Value> = services.into_iter().map(Value::from).collect();
    put(&mut item.attrs, "services", services.into());
    put(&mut item.attrs, "working_dir", working_dir.into());
    put(&mut item.attrs, "config_files", config_files.into());
    item.attrs.insert("containers".to_owned(), count.into());
    if degraded {
        item.attrs.insert("degraded".to_owned(), true.into());
    }
    item
}
