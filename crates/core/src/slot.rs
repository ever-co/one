//! Who may bind and fill a shared slot.
//!
//! A shared slot is one value (a provider behind a lock) that every plugin's resource map holds a
//! copy of; the copies share the provider. The server's composition holds the **root's copy**: it
//! binds a copy to each plugin it hands a map to ([`SlotBinding::bind`]), and only the root's copy
//! may do so: a bound copy cannot be bound again, so no plugin can turn its copy into another
//! plugin's, or into the providing plugin's. Only the root's copy and the copy bound for the plugin
//! that provides the slot may install the provider ([`SlotBinding::may_install`]), since every copy
//! shares it and any other plugin's would replace it for every plugin.
//!
//! [`BoundSlot`] is that rule for a slot with one provider behind it: the contracts'
//! single-provider slots hold one, implement [`SingleProvider`] (with
//! [`single_provider_slot!`](crate::single_provider_slot)) and refuse an `install` through any copy
//! but the root's and the provider's.
//!
//! [`KeyedSlot`] is that rule for a slot of many providers, one per key: a provider plugin's copy
//! registers only the keys it provides, and only the root's copy replaces another holder's value.

use std::fmt;
use std::sync::{Arc, LockResult, PoisonError, RwLock, RwLockReadGuard};

use crate::OneError;

/// Which plugin a copy of a shared slot speaks for, and whether that plugin provides the slot.
/// The default is the root's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotBinding {
    /// The plugin this copy is bound to; `None` for the root's copy.
    caller: Option<&'static str>,
    /// The plugin provides the slot: its copy may install the provider.
    provides: bool,
}

impl SlotBinding {
    /// The root's copy: it binds and installs.
    pub const ROOT: Self = Self {
        caller: None,
        provides: false,
    };

    /// The plugin this copy speaks for; `None` for the root's copy.
    #[must_use]
    pub const fn caller(self) -> Option<&'static str> {
        self.caller
    }

    /// Whether this is the root's copy.
    #[must_use]
    pub const fn is_root(self) -> bool {
        self.caller.is_none()
    }

    /// The binding of a copy for `plugin` (that provides the slot when `provides`), made from
    /// this one. Only the root's copy binds.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already: it stays as it is.
    pub fn bind(self, slot: &str, plugin: &'static str, provides: bool) -> Result<Self, OneError> {
        if let Some(caller) = self.caller {
            return Err(OneError::forbidden(format!(
                "not-the-root: the `{caller}` plugin's copy of the {slot} slot is bound already \
                 and cannot be bound again; only the server binds a slot to a plugin"
            )));
        }
        Ok(Self {
            caller: Some(plugin),
            provides,
        })
    }

    /// Whether this copy may install the slot's provider: the root's copy, and the copy bound
    /// for the plugin that provides the slot.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) for any other plugin's copy.
    pub fn may_install(self, slot: &str) -> Result<(), OneError> {
        match self.caller {
            Some(caller) if !self.provides => Err(OneError::forbidden(format!(
                "not-the-provider: the `{caller}` plugin's copy of the {slot} slot cannot install \
                 its provider"
            ))),
            _ => Ok(()),
        }
    }

    /// Whether this copy may speak for `plugin`: the root's copy speaks for any, a bound copy
    /// only for its own plugin.
    ///
    /// # Errors
    /// `not-the-caller` (forbidden) for another plugin than this copy's.
    pub fn speaks_for(self, slot: &str, plugin: &str) -> Result<(), OneError> {
        match self.caller {
            Some(caller) if caller != plugin => Err(OneError::forbidden(format!(
                "not-the-caller: this copy of the {slot} slot speaks for the `{caller}` plugin, \
                 not for `{plugin}`"
            ))),
            _ => Ok(()),
        }
    }
}

/// A slot with one provider behind a lock, shared by every copy, and this copy's [`SlotBinding`].
/// Without the binding, any plugin could install its own provider in place of the real one, at
/// `init` or later, and every plugin would then use it: an approval policy that approves
/// everything, an image verifier that passes every image. The server binds each plugin's copy
/// ([`SingleProvider::bound_to`], [`SingleProvider::bound_as_provider`]); only the root's copy and
/// the provider's install.
pub struct BoundSlot<T: ?Sized> {
    inner: Arc<RwLock<Option<Arc<T>>>>,
    binding: SlotBinding,
}

impl<T: ?Sized> Clone for BoundSlot<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding,
        }
    }
}

impl<T: ?Sized> Default for BoundSlot<T> {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(None)),
            binding: SlotBinding::ROOT,
        }
    }
}

impl<T: ?Sized> fmt::Debug for BoundSlot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundSlot")
            .field("slot", &Self::name())
            .field("installed", &self.is_installed())
            .field("bound_to", &self.binding.caller())
            .finish_non_exhaustive()
    }
}

impl<T: ?Sized> BoundSlot<T> {
    /// An empty slot (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot's name in a refusal: the provider's trait, without its path.
    #[must_use]
    pub fn name() -> &'static str {
        let full = std::any::type_name::<T>();
        let bare = full.strip_prefix("dyn ").unwrap_or(full);
        bare.rsplit("::").next().unwrap_or(bare)
    }

    /// Which plugin this copy speaks for, and whether it provides the slot.
    #[must_use]
    pub fn binding(&self) -> SlotBinding {
        self.binding
    }

    /// A copy (the same provider, installed or not) bound to `plugin`, which provides the slot
    /// when `provides`.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound(&self, plugin: &'static str, provides: bool) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding.bind(Self::name(), plugin, provides)?,
        })
    }

    /// Installs the provider, through the root's copy or the providing plugin's only (a later
    /// install there replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the provider is unchanged.
    pub fn install(&self, provider: Arc<T>) -> Result<(), OneError> {
        self.binding.may_install(Self::name())?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(provider);
        Ok(())
    }

    /// Installs the provider only when none is: whoever came first keeps it. Through the root's
    /// copy or the providing plugin's only. Answers whether this one was installed.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the provider is unchanged.
    pub fn install_first(&self, provider: Arc<T>) -> Result<bool, OneError> {
        self.binding.may_install(Self::name())?;
        let mut slot = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Ok(false);
        }
        *slot = Some(provider);
        Ok(true)
    }

    /// The installed provider, if any.
    #[must_use]
    pub fn get(&self) -> Option<Arc<T>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a provider is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// The provider's lock, read as `RwLock::read` reads it (the slots that held the lock
    /// themselves read it this way).
    ///
    /// # Errors
    /// A poisoned lock, as `RwLock::read`.
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, Option<Arc<T>>>> {
        self.inner.read()
    }
}

/// A contract's single-provider slot: a type that holds a [`BoundSlot`], which the server binds to
/// each plugin it hands a map to. Implement it with
/// [`single_provider_slot!`](crate::single_provider_slot).
pub trait SingleProvider: Sized {
    /// The provider's trait object.
    type Provider: ?Sized;

    /// The slot this type holds.
    fn slot(&self) -> &BoundSlot<Self::Provider>;

    /// This type holding `slot`, a copy of its own.
    #[must_use]
    fn with_slot(&self, slot: BoundSlot<Self::Provider>) -> Self;

    /// A copy (the same provider, installed or not) bound to `plugin`, which does not provide
    /// the slot: it reads as before, and its `install` is refused. The server binds each
    /// plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(self.with_slot(self.slot().bound(plugin, false)?))
    }

    /// [`SingleProvider::bound_to`] for the plugin that provides the slot: its copy may also
    /// install it.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(self.with_slot(self.slot().bound(plugin, true)?))
    }
}

/// Implements [`SingleProvider`] for a struct whose only field `$field` is a
/// `BoundSlot<$provider>`.
#[macro_export]
macro_rules! single_provider_slot {
    ($slot:ty, $field:ident, $provider:ty) => {
        impl $crate::slot::SingleProvider for $slot {
            type Provider = $provider;

            fn slot(&self) -> &$crate::slot::BoundSlot<$provider> {
                &self.$field
            }

            fn with_slot(&self, $field: $crate::slot::BoundSlot<$provider>) -> Self {
                Self { $field }
            }
        }
    };
}

/// What a [`KeyedSlot`] is called in its refusals and its log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyedNames {
    /// The slot, as a refused re-bind names it: `secrets backends`, `metric pushers`.
    pub slot: &'static str,
    /// One of its values: `backend`, `metric pusher`.
    pub what: &'static str,
    /// What a value's key is: `id`, `kind`.
    pub key: &'static str,
}

/// One registered value: its key, read once when it was registered, and who holds the key (the
/// plugin whose copy registered it first; `None` for the root's copy).
struct Held<K, V: ?Sized> {
    key: K,
    holder: Option<&'static str>,
    value: Arc<V>,
}

/// A shared slot of many providers, one per key (a secrets backend per id, a metric pusher per
/// kind), shared by every copy, and this copy's [`SlotBinding`] and the keys its plugin provides
/// (one copy of the rule, where each registry kept its own). The server binds each plugin's copy
/// ([`KeyedSlot::bound_to`], [`KeyedSlot::bound_as_provider`]):
/// - the root's copy registers any key, and replaces any key's value (a test puts a double in a
///   provider's place); the key keeps its holder;
/// - a provider plugin's copy registers only the keys it provides, whoever registers first, and
///   replaces only the values of the keys it holds;
/// - any other plugin's copy registers none.
///
/// A value's key is read once, when it is registered, and lookups match the key read then. Each
/// refusal is logged with the plugin, the key and what the value is, never a value, once the lock
/// is released.
pub struct KeyedSlot<K, V: ?Sized> {
    list: Arc<RwLock<Vec<Held<K, V>>>>,
    binding: SlotBinding,
    /// The keys this copy registers: a provider plugin's own; none for any other plugin's.
    provides: &'static [&'static str],
    names: KeyedNames,
}

impl<K, V: ?Sized> Clone for KeyedSlot<K, V> {
    fn clone(&self) -> Self {
        Self {
            list: Arc::clone(&self.list),
            binding: self.binding,
            provides: self.provides,
            names: self.names,
        }
    }
}

impl<K: fmt::Debug + Clone, V: ?Sized> fmt::Debug for KeyedSlot<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<K> = self
            .list
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|held| held.key.clone())
            .collect();
        f.debug_struct("KeyedSlot")
            .field("slot", &self.names.slot)
            .field("keys", &keys)
            .field("bound_to", &self.binding.caller())
            .field("provides", &self.provides)
            .finish_non_exhaustive()
    }
}

impl<K: Clone + AsRef<str> + fmt::Display, V: ?Sized> KeyedSlot<K, V> {
    /// An empty slot (the root's copy), called `names` in its refusals and logs.
    #[must_use]
    pub fn new(names: KeyedNames) -> Self {
        Self {
            list: Arc::default(),
            binding: SlotBinding::ROOT,
            provides: &[],
            names,
        }
    }

    /// This copy's binding.
    #[must_use]
    pub fn binding(&self) -> SlotBinding {
        self.binding
    }

    /// The keys this copy registers.
    #[must_use]
    pub fn provides(&self) -> &'static [&'static str] {
        self.provides
    }

    /// A copy (the same values) bound to `plugin`, which registers none: its `register` is
    /// refused. The server binds each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already; the refusal is logged.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        self.bound(plugin, false, &[])
    }

    /// [`KeyedSlot::bound_to`] for a plugin that provides the values of `keys`: its copy
    /// registers those and no other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already; the refusal is logged.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        keys: &'static [&'static str],
    ) -> Result<Self, OneError> {
        self.bound(plugin, true, keys)
    }

    fn bound(
        &self,
        plugin: &'static str,
        as_provider: bool,
        provides: &'static [&'static str],
    ) -> Result<Self, OneError> {
        let binding = self
            .binding
            .bind(self.names.slot, plugin, as_provider)
            .inspect_err(|_| {
                tracing::warn!(
                    plugin = self.binding.caller().unwrap_or("server"),
                    to = plugin,
                    "refused a re-bind of a plugin's copy of the {}",
                    self.names.slot
                );
            })?;
        Ok(Self {
            list: Arc::clone(&self.list),
            binding,
            provides,
            names: self.names,
        })
    }

    /// Adds `value` under its key, read once, here, with `key_of`, through the root's copy or a
    /// provider plugin's only (the rules are the type's).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that provides nothing, for a key the copy
    /// does not provide, or for a key another holds (the root's copy holds the keys it registered
    /// first); the values are unchanged. Each refusal is logged with the plugin, the key and
    /// what the value is, once the lock is released. Keys are compared as their text
    /// (`as_ref()`), here as in [`KeyedSlot::get`] and the provides check.
    pub fn register(&self, value: Arc<V>, key_of: impl FnOnce(&V) -> K) -> Result<(), OneError> {
        let key = key_of(&value);
        // A value replaced here is dropped once the lock is released, so a `Drop` that logs or
        // reads the registry never runs under it.
        let mut replaced: Option<Arc<V>> = None;
        let caller = self.binding.caller();
        let KeyedNames {
            slot,
            what,
            key: named,
        } = self.names;
        let refused = if let Err(error) = self.binding.may_install(slot) {
            Some(("the plugin provides none".to_owned(), error))
        } else if let Some(plugin) = caller.filter(|_| !self.provides.contains(&key.as_ref())) {
            let own = self
                .provides
                .iter()
                .map(|each| format!("`{each}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let error = OneError::forbidden(format!(
                "not-the-provider: the `{plugin}` plugin cannot register the `{key}` {what}; it \
                 provides {own} only"
            ));
            Some((format!("the plugin does not provide this {named}"), error))
        } else {
            let mut list = self.list.write().unwrap_or_else(PoisonError::into_inner);
            match list
                .iter_mut()
                .find(|held| held.key.as_ref() == key.as_ref())
            {
                Some(held) if caller.is_none() || held.holder == caller => {
                    replaced = Some(std::mem::replace(&mut held.value, value));
                    None
                }
                Some(held) => {
                    let holder = held.holder.map_or_else(
                        || "the server registered it".to_owned(),
                        |holder| format!("the `{holder}` plugin provides it"),
                    );
                    let error = OneError::forbidden(format!(
                        "not-the-provider: the `{}` plugin cannot register the `{key}` {what}; \
                         {holder}, and only the server replaces it",
                        caller.unwrap_or("server")
                    ));
                    Some((format!("another holds this {named}"), error))
                }
                None => {
                    list.push(Held {
                        key: key.clone(),
                        holder: caller,
                        value,
                    });
                    None
                }
            }
            // The write lock is released here, before the refusal is logged and before a
            // replaced value is dropped.
        };
        drop(replaced);
        match refused {
            None => Ok(()),
            Some((why, error)) => {
                tracing::warn!(
                    plugin = caller.unwrap_or("server"),
                    id = %key,
                    kind = what,
                    "refused a {what} register: {why}"
                );
                Err(error)
            }
        }
    }

    /// The value registered under `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Arc<V>> {
        self.list
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|held| held.key.as_ref() == key)
            .map(|held| Arc::clone(&held.value))
    }

    /// The keys, in the order they were first registered.
    #[must_use]
    pub fn keys(&self) -> Vec<K> {
        self.list
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|held| held.key.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{BoundSlot, SingleProvider, SlotBinding};

    trait Policy: Send + Sync {
        fn approves(&self) -> bool;
    }

    struct Approves(bool);

    impl Policy for Approves {
        fn approves(&self) -> bool {
            self.0
        }
    }

    #[derive(Clone, Default)]
    struct Policies {
        inner: BoundSlot<dyn Policy>,
    }

    crate::single_provider_slot!(Policies, inner, dyn Policy);

    fn approves(slot: &Policies) -> Option<bool> {
        slot.inner.get().map(|policy| policy.approves())
    }

    /// Every copy shares one provider; only the root's copy and the provider's install it. Another
    /// plugin's copy is refused, at any time, and the provider is unchanged; a bound copy is never
    /// bound again. Control: the provider's copy replaces it.
    #[test]
    fn a_single_provider_slot_installs_only_through_the_root_and_the_provider() {
        let root = Policies::default();
        assert_eq!(BoundSlot::<dyn Policy>::name(), "Policy");
        assert!(root.inner.binding().is_root());
        let provider = root.bound_as_provider("approvals").unwrap();
        let other = root.bound_to("teams").unwrap();
        assert_eq!(other.inner.binding().caller(), Some("teams"));

        provider.inner.install(Arc::new(Approves(false))).unwrap();
        assert_eq!(approves(&root), Some(false), "every copy shares it");
        let refused = other
            .inner
            .install(Arc::new(Approves(true)))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        assert!(refused.contains("`teams`"), "{refused}");
        assert!(refused.contains("Policy"), "{refused}");
        assert!(
            other.inner.install_first(Arc::new(Approves(true))).is_err(),
            "nor when empty, first"
        );
        for copy in [&root, &provider, &other] {
            assert_eq!(approves(copy), Some(false), "unchanged");
        }

        for copy in [&provider, &other] {
            for again in [
                copy.bound_to("discovery"),
                copy.bound_as_provider("discovery"),
            ] {
                let again = again.err().map(|e| e.to_string()).unwrap_or_default();
                assert!(again.contains("not-the-root"), "{again}");
            }
        }

        provider.inner.install(Arc::new(Approves(true))).unwrap();
        assert_eq!(approves(&other), Some(true), "the provider replaces it");
        root.inner.install(Arc::new(Approves(false))).unwrap();
        assert_eq!(approves(&provider), Some(false), "and so does the root");
        assert!(
            !provider
                .inner
                .install_first(Arc::new(Approves(true)))
                .unwrap(),
            "the first one stays"
        );
        assert_eq!(approves(&root), Some(false));
        let empty = Policies::default().bound_as_provider("approvals").unwrap();
        assert!(empty.inner.install_first(Arc::new(Approves(true))).unwrap());
        assert_eq!(approves(&empty), Some(true));
    }

    #[test]
    fn the_root_binds_once_and_only_the_provider_installs() {
        let root = SlotBinding::ROOT;
        assert!(root.is_root());
        assert!(root.may_install("test").is_ok(), "the root installs");
        let plugin = root.bind("test", "teams", false).unwrap();
        let provider = root.bind("test", "resources", true).unwrap();
        assert_eq!(plugin.caller(), Some("teams"));
        assert!(
            provider.may_install("test").is_ok(),
            "the provider installs"
        );
        let refused = plugin.may_install("test").unwrap_err().to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        assert!(refused.contains("`teams`"), "{refused}");

        // A bound copy is never bound again: not as another plugin, not as the provider.
        for copy in [plugin, provider] {
            for provides in [false, true] {
                let again = copy.bind("test", "discovery", provides).unwrap_err();
                assert!(again.to_string().contains("not-the-root"), "{again}");
            }
        }

        assert!(plugin.speaks_for("test", "teams").is_ok());
        assert!(root.speaks_for("test", "anyone").is_ok());
        let stranger = plugin.speaks_for("test", "discovery").unwrap_err();
        assert!(
            stranger.to_string().contains("not-the-caller"),
            "{stranger}"
        );
    }

    /// A value a [`super::KeyedSlot`] holds in these tests: a provider with a name, its key.
    trait Named: Send + Sync {
        fn name(&self) -> &'static str;
    }

    struct Fixed(&'static str);

    impl Named for Fixed {
        fn name(&self) -> &'static str {
            self.0
        }
    }

    /// A value whose name changes after it is registered (a bug, or a provider after another's
    /// place): the slot keeps the key it read at registration.
    struct Renamed(std::sync::atomic::AtomicBool);

    impl Named for Renamed {
        fn name(&self) -> &'static str {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                "alpha"
            } else {
                "renamed"
            }
        }
    }

    const NAMES: super::KeyedNames = super::KeyedNames {
        slot: "test providers",
        what: "test provider",
        key: "id",
    };

    fn keyed() -> super::KeyedSlot<String, dyn Named> {
        super::KeyedSlot::new(NAMES)
    }

    fn register(
        slot: &super::KeyedSlot<String, dyn Named>,
        value: Arc<dyn Named>,
    ) -> Result<(), crate::OneError> {
        slot.register(value, |named| named.name().to_owned())
    }

    fn is(slot: &super::KeyedSlot<String, dyn Named>, key: &str, value: &Arc<dyn Named>) -> bool {
        slot.get(key).is_some_and(|held| Arc::ptr_eq(&held, value))
    }

    /// The rule every keyed registry shares, in one place. A copy bound to a plugin that provides
    /// nothing registers nothing. A provider's copy registers the keys it provides, whoever
    /// registers first, and replaces its own; it is refused a key it does not provide and a key
    /// another holds, naming the holder. The root's copy registers any key and replaces any; the
    /// key keeps its holder. A bound copy is not bound again.
    #[test]
    fn a_keyed_slot_registers_through_the_roots_copy_and_each_providers_own_keys() {
        let root = keyed();
        let alpha = root.bound_as_provider("plugin-alpha", &["alpha"]).unwrap();
        let beta = root.bound_as_provider("plugin-beta", &["beta"]).unwrap();
        let reader = root.bound_to("plugin-reader").unwrap();

        let refused = register(&reader, Arc::new(Fixed("alpha")))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        let refused = register(&alpha, Arc::new(Fixed("beta")))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("provides `alpha` only"), "{refused}");
        assert!(
            root.keys().is_empty(),
            "nothing was registered: {:?}",
            root.keys()
        );

        let first: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        register(&alpha, first.clone()).unwrap();
        assert!(is(&reader, "alpha", &first), "every copy reaches it");
        let own: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        register(&alpha, own.clone()).unwrap();
        assert!(is(&root, "alpha", &own), "the holder replaces its own");

        // The root's copy replaces another's value, and the key keeps its holder.
        let double: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        register(&root, double.clone()).unwrap();
        assert!(is(&alpha, "alpha", &double));
        let again: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        register(&alpha, again.clone()).unwrap();
        assert!(
            is(&root, "alpha", &again),
            "plugin-alpha still holds `alpha`"
        );

        // A key the root registered first is refused to its provider.
        let server: Arc<dyn Named> = Arc::new(Fixed("beta"));
        register(&root, server.clone()).unwrap();
        let refused = register(&beta, Arc::new(Fixed("beta")))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        assert!(refused.contains("the server registered it"), "{refused}");
        assert!(is(&root, "beta", &server));

        // A key another plugin holds names it.
        let gamma = root.bound_as_provider("plugin-gamma", &["alpha"]).unwrap();
        let refused = register(&gamma, Arc::new(Fixed("alpha")))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the `plugin-alpha` plugin provides it"),
            "{refused}"
        );
        assert!(is(&root, "alpha", &again));

        let refused = alpha.bound_to("plugin-beta").unwrap_err().to_string();
        assert!(refused.contains("not-the-root"), "{refused}");
        assert_eq!(root.keys(), ["alpha", "beta"]);
    }

    /// For every keyed registry, as for the secrets unit: the key is read once, at registration. A
    /// value registered as `renamed` and then renamed `alpha` stays `renamed`, and the real
    /// `alpha`, registered after it by its provider, is the one found under `alpha`.
    #[test]
    fn a_keyed_slot_reads_each_key_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let root = keyed();
        let alpha = root.bound_as_provider("plugin-alpha", &["alpha"]).unwrap();
        let renamed = Arc::new(Renamed(AtomicBool::new(false)));
        let reads = AtomicUsize::new(0);
        root.register(renamed.clone(), |named| {
            reads.fetch_add(1, Ordering::SeqCst);
            named.name().to_owned()
        })
        .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1, "the key was read once");
        renamed.0.store(true, Ordering::SeqCst);
        let real: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        register(&alpha, real.clone()).unwrap();
        assert!(is(&root, "alpha", &real), "`alpha` is the real one");
        let held: Arc<dyn Named> = renamed;
        assert!(is(&root, "renamed", &held));
        assert_eq!(root.keys(), ["renamed", "alpha"]);
    }

    /// A subscriber that records, for each event, whether the slot's lock was free.
    struct LockProbe {
        slot: super::KeyedSlot<String, dyn Named>,
        free: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl tracing::Subscriber for LockProbe {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, _: &tracing::Event<'_>) {
            let free = self.slot.list.try_write().is_ok();
            self.free
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(free);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Each refusal is logged once the slot's lock is released, so a subscriber that writes
    /// synchronously never holds up a reader. The probe logs one event for each of the three
    /// refusals and finds the lock free each time.
    #[test]
    fn a_keyed_slot_logs_each_refusal_after_its_lock_is_released() {
        let root = keyed();
        let free = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe = LockProbe {
            slot: root.clone(),
            free: Arc::clone(&free),
        };
        tracing::subscriber::with_default(probe, || {
            // tracing caches whether a log line has a subscriber, process-wide. A test on another
            // thread that hit the slot's `warn!` first, while this probe was being installed, could
            // leave it cached as "none" and the probe saw no event at all (CI: `[]`). Asked again
            // here, with the probe installed, before each refusal.
            let refused = |slot: &super::KeyedSlot<String, dyn Named>, value: &'static str| {
                tracing::callsite::rebuild_interest_cache();
                register(slot, Arc::new(Fixed(value))).is_err()
            };
            let alpha = root.bound_as_provider("plugin-alpha", &["alpha"]).unwrap();
            let reader = root.bound_to("plugin-reader").unwrap();
            register(&root, Arc::new(Fixed("alpha"))).unwrap();
            assert!(refused(&reader, "alpha"));
            assert!(refused(&alpha, "beta"));
            assert!(refused(&alpha, "alpha"));
        });
        let free = free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            free,
            [true, true, true],
            "one event per refusal, each with the lock free"
        );
    }

    /// A value that records, when it is dropped, whether the slot's lock was free.
    struct DropProbe {
        slot: Option<super::KeyedSlot<String, dyn Named>>,
        free: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl Named for DropProbe {
        fn name(&self) -> &'static str {
            "alpha"
        }
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if let Some(slot) = self.slot.take() {
                let free = slot.list.try_write().is_ok();
                self.free
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(free);
            }
        }
    }

    /// A replaced value is dropped once the slot's lock is released, so a `Drop` that logs or reads
    /// the registry never runs under the lock (and never deadlocks on it). The probe records, when
    /// it is dropped, whether the lock is free: its holder replaces it once, and the root's copy
    /// replaces the next.
    #[test]
    fn a_keyed_slot_drops_a_replaced_value_after_its_lock_is_released() {
        let root = keyed();
        let alpha = root.bound_as_provider("plugin-alpha", &["alpha"]).unwrap();
        let free = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe = || -> Arc<dyn Named> {
            Arc::new(DropProbe {
                slot: Some(root.clone()),
                free: Arc::clone(&free),
            })
        };
        register(&alpha, probe()).unwrap();
        register(&alpha, probe()).unwrap();
        register(&root, Arc::new(Fixed("alpha"))).unwrap();
        let free = free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            free,
            [true, true],
            "each replaced value is dropped with the lock free"
        );
    }

    /// A key whose own equality ignores case, while its text keeps the case it was given.
    #[derive(Clone)]
    struct Folded(String);

    impl PartialEq for Folded {
        fn eq(&self, other: &Self) -> bool {
            self.0.eq_ignore_ascii_case(&other.0)
        }
    }

    impl AsRef<str> for Folded {
        fn as_ref(&self) -> &str {
            &self.0
        }
    }

    impl std::fmt::Display for Folded {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    /// Registering compares keys as their text, as finding and the provides check do. A key type
    /// whose own equality ignores case does not make `Alpha` and `alpha` one key: each is
    /// registered, and each is found.
    #[test]
    fn a_keyed_slot_compares_keys_as_text_when_it_registers() {
        let root: super::KeyedSlot<Folded, dyn Named> = super::KeyedSlot::new(NAMES);
        let upper: Arc<dyn Named> = Arc::new(Fixed("Alpha"));
        let lower: Arc<dyn Named> = Arc::new(Fixed("alpha"));
        root.register(upper.clone(), |named| Folded(named.name().to_owned()))
            .unwrap();
        root.register(lower.clone(), |named| Folded(named.name().to_owned()))
            .unwrap();
        assert!(
            root.get("Alpha")
                .is_some_and(|held| Arc::ptr_eq(&held, &upper))
        );
        assert!(
            root.get("alpha")
                .is_some_and(|held| Arc::ptr_eq(&held, &lower))
        );
        assert_eq!(root.keys().len(), 2);
    }
}
