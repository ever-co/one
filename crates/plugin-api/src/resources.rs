//! Shared resources the host hands to plugins.
//!
//! The contract crate cannot name a database pool, a real-time hub or an HTTP client — that would
//! put I/O crates into the one crate every plugin implements. So the composition root puts those
//! handles into a typed map, and a plugin takes out the ones it needs by type during `init`:
//!
//! ```text
//! let pool: PgPool = cx.resources().require::<PgPool>(MANIFEST.id)?;
//! ```
//!
//! The plugin itself depends on the crate that defines the type (it sits above that tier), so the
//! lookup is typed at both ends and the contract stays dependency-free.

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::error::{PluginError, PluginResult};
use crate::manifest::PluginId;

/// One handle, and its type's name (for [`Resources::type_names`]).
#[derive(Clone)]
struct Entry {
    name: &'static str,
    value: Arc<dyn Any + Send + Sync>,
}

impl Entry {
    fn of<T: Any + Send + Sync>(value: T) -> Self {
        Self {
            name: std::any::type_name::<T>(),
            value: Arc::new(value),
        }
    }
}

/// A type-keyed map of shared handles. Cheap to clone.
#[derive(Clone, Default)]
pub struct Resources {
    map: Arc<HashMap<TypeId, Entry>>,
    /// The types found through this map or a clone of it: which handles the plugin holding it
    /// took. A map built with [`Resources::with`] or [`Resources::without`] starts afresh.
    taken: Arc<Mutex<HashSet<TypeId>>>,
}

impl std::fmt::Debug for Resources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resources")
            .field("len", &self.map.len())
            .finish_non_exhaustive()
    }
}

impl Resources {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a handle, replacing any previous one of the same type. Builder-style, used only by
    /// the composition root before any plugin initialises.
    #[must_use]
    pub fn with<T: Any + Send + Sync + Clone>(self, value: T) -> Self {
        let mut map: HashMap<TypeId, Entry> = (*self.map).clone();
        map.insert(TypeId::of::<T>(), Entry::of(value));
        Self {
            map: Arc::new(map),
            taken: Arc::default(),
        }
    }

    /// Like [`Resources::with`], but the new map keeps this one's record of what was taken (it is
    /// still the same plugin's view): the root binds a slot to the plugin it hands the map to
    /// without changing what [`Resources::taken`] answers about the map.
    #[must_use]
    pub fn with_same_record<T: Any + Send + Sync + Clone>(&self, value: T) -> Self {
        let mut map: HashMap<TypeId, Entry> = (*self.map).clone();
        map.insert(TypeId::of::<T>(), Entry::of(value));
        Self {
            map: Arc::new(map),
            taken: Arc::clone(&self.taken),
        }
    }

    /// The same handles without the one of type `T`, so a plugin given this map cannot take
    /// it: with per-plugin database roles, the shared map holds no pool and each plugin's own
    /// map holds its own (spec 010).
    #[must_use]
    pub fn without<T: Any + Send + Sync + Clone>(self) -> Self {
        let mut map: HashMap<TypeId, Entry> = (*self.map).clone();
        map.remove(&TypeId::of::<T>());
        Self {
            map: Arc::new(map),
            taken: Arc::default(),
        }
    }

    /// The handle of type `T`, if the root provided one.
    #[must_use]
    pub fn get<T: Any + Send + Sync + Clone>(&self) -> Option<T> {
        let found = self
            .map
            .get(&TypeId::of::<T>())
            .and_then(|entry| entry.value.downcast_ref::<T>())
            .cloned();
        if found.is_some()
            && let Ok(mut taken) = self.taken.lock()
        {
            taken.insert(TypeId::of::<T>());
        }
        found
    }

    /// Whether the handle of type `T` was taken through this map or a clone of it (the root
    /// counts the database pools plugins hold, for its connection budget).
    #[must_use]
    pub fn taken<T: Any + Send + Sync + Clone>(&self) -> bool {
        self.taken
            .lock()
            .is_ok_and(|taken| taken.contains(&TypeId::of::<T>()))
    }

    /// The handle of type `T`, or an init error naming the plugin and the missing type.
    ///
    /// # Errors
    /// [`PluginError::Init`] when the root did not provide `T` — a wiring bug, reported at boot.
    pub fn require<T: Any + Send + Sync + Clone>(&self, plugin: PluginId) -> PluginResult<T> {
        self.get::<T>().ok_or_else(|| {
            PluginError::init(
                plugin,
                format!("resource `{}` was not provided", std::any::type_name::<T>()),
            )
        })
    }

    /// How many handles are present.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The type of each handle, by its name (`std::any::type_name`), sorted.
    #[must_use]
    pub fn type_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self.map.values().map(|entry| entry.name).collect();
        names.sort_unstable();
        names
    }

    /// The types whose handle `other` holds unchanged: the very value this map holds, not one put
    /// in its place (as the root puts each plugin's bound copy of a shared slot in that plugin's
    /// map), by name, sorted. The composition checks with it that no shared slot of the root's map
    /// reaches a plugin unbound.
    #[must_use]
    pub fn same_handles(&self, other: &Resources) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self
            .map
            .iter()
            .filter(|(id, entry)| {
                other
                    .map
                    .get(id)
                    .is_some_and(|theirs| Arc::ptr_eq(&theirs.value, &entry.value))
            })
            .map(|(_, entry)| entry.name)
            .collect();
        names.sort_unstable();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::Resources;
    use crate::{PluginError, PluginId};

    #[derive(Debug, Clone, PartialEq)]
    struct Pool(u32);

    #[test]
    fn a_handle_is_found_by_type() {
        let resources = Resources::new().with(Pool(7));
        assert_eq!(resources.get::<Pool>(), Some(Pool(7)));
        assert_eq!(resources.get::<String>(), None);
    }

    #[test]
    fn a_missing_handle_is_a_boot_error_naming_the_plugin() {
        let error = Resources::new()
            .require::<Pool>(PluginId::new("hello"))
            .expect_err("nothing provided");
        assert!(matches!(error, PluginError::Init { .. }), "got {error:?}");
        assert!(error.to_string().contains("hello"));
    }

    #[test]
    fn later_values_replace_earlier_ones_of_the_same_type() {
        let resources = Resources::new().with(Pool(1)).with(Pool(2));
        assert_eq!(resources.get::<Pool>(), Some(Pool(2)));
        assert_eq!(resources.len(), 1);
    }

    #[test]
    fn a_handle_left_out_cannot_be_taken_and_taking_is_counted_per_map() {
        let shared = Resources::new().with(Pool(1)).with(String::from("hub"));
        let own = shared.clone().with(Pool(2));
        let none = shared.clone().without::<Pool>();
        assert_eq!(none.get::<Pool>(), None);
        assert_eq!(none.get::<String>().as_deref(), Some("hub"));
        assert!(none.require::<Pool>(PluginId::new("contact")).is_err());

        let given = own.clone();
        assert!(!own.taken::<Pool>());
        assert_eq!(given.get::<Pool>(), Some(Pool(2)));
        assert!(own.taken::<Pool>(), "a clone shares the record");
        assert!(!shared.taken::<Pool>(), "another map keeps its own");
    }

    #[test]
    fn a_value_put_in_with_the_same_record_keeps_what_was_taken() {
        let shared = Resources::new().with(Pool(1)).with(String::from("hub"));
        let bound = shared.with_same_record(String::from("bound"));
        assert_eq!(bound.get::<String>().as_deref(), Some("bound"));
        assert_eq!(
            shared.get::<String>().as_deref(),
            Some("hub"),
            "the first map is unchanged"
        );
        assert!(!shared.taken::<Pool>());
        assert_eq!(bound.get::<Pool>(), Some(Pool(1)));
        assert!(
            shared.taken::<Pool>(),
            "taken through the new map, seen by the first"
        );
        // Control: `with` starts a new record.
        let fresh = shared.clone().with(String::from("other"));
        assert!(!fresh.taken::<Pool>());
    }

    /// The composition's unit lists the types of the root's map and the handles a plugin's map
    /// holds unchanged.
    #[test]
    fn the_types_are_named_and_the_handles_kept_unchanged_are_told_apart() {
        let shared = Resources::new().with(Pool(1)).with(String::from("hub"));
        let pool = std::any::type_name::<Pool>();
        let string = std::any::type_name::<String>();
        let mut both = vec![pool, string];
        both.sort_unstable();
        assert_eq!(shared.type_names(), both);
        assert_eq!(
            shared.same_handles(&shared.clone()),
            both,
            "a clone keeps every handle"
        );

        // A value put in its place is not the same handle, even an equal one.
        let own = shared.with_same_record(Pool(1));
        assert_eq!(shared.same_handles(&own), vec![string]);
        assert_eq!(own.same_handles(&shared), vec![string]);
        // A handle the other map lacks is not kept either.
        let none = shared.clone().without::<String>();
        assert_eq!(shared.same_handles(&none), vec![pool]);
        assert_eq!(Resources::new().same_handles(&shared), Vec::<&str>::new());
        assert!(!shared.taken::<Pool>(), "naming and comparing take nothing");
    }
}
