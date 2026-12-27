//! Key rotation of an encrypted volume (spec 034 / H13 decision 21).
//!
//! `volumes.rekey` replaces the volume's key slot online (the next key added, the current one
//! removed); `volumes.reencrypt` also re-encrypts its master key, throttled. Both run the same
//! three steps:
//!
//! 1. the key store begins a rotation: the next key, made and sealed beside the current one;
//! 2. the volume's target does the work, asking for both keys by version over the node's lease;
//! 3. the store ends the rotation: the next key becomes the current one, the old is gone.
//!
//! A failure in step 2 leaves the rotation under way, and running it again asks the store for the
//! same next key, so the node finishes what it started (its steps are idempotent). Until step 3,
//! the current key still opens the volume: a node that restarts meanwhile unlocks it as before.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::volume_target::{KeyRotation, VolumeKeyStore};

/// What a rotation does on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// A new key slot (`volumes.rekey`).
    Rekey,
    /// A new master key, then a new key slot, at most `rate_mibps` (`volumes.reencrypt`).
    Reencrypt {
        /// MiB per second.
        rate_mibps: u32,
    },
}

/// Rotates the key of the volume `resource` of `workspace`: begin, `apply` on the target, end.
///
/// # Errors
/// The store's refusal (a volume without a key), or `apply`'s failure, after which the rotation
/// stays under way for the next run.
pub async fn rotate<F, Fut>(
    keys: &dyn VolumeKeyStore,
    workspace: WorkspaceId,
    resource: &str,
    how: Rotation,
    apply: F,
) -> Result<KeyRotation, OneError>
where
    F: FnOnce(KeyRotation, Rotation) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let rotation = keys.begin_rotation(workspace, resource).await?;
    apply(rotation, how).await.map_err(|why| {
        OneError::Conflict(format!(
            "volume-rotation: version {} to {} did not finish on the target ({why}); run it \
             again to finish it",
            rotation.from_version, rotation.to_version
        ))
    })?;
    keys.end_rotation(workspace, resource, rotation.to_version)
        .await?;
    Ok(rotation)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    /// Keys in memory: version → key, the current version, and the next.
    #[derive(Default)]
    struct Keys(Mutex<BTreeMap<String, (u32, Option<u32>)>>);

    #[async_trait]
    impl VolumeKeyStore for Keys {
        async fn lease(&self, _: WorkspaceId, resource: &str, _: u32) -> Result<String, OneError> {
            let mut keys = self.0.lock().unwrap();
            let (current, _) = *keys.entry(resource.to_owned()).or_insert((1, None));
            Ok(format!("key-{current}"))
        }

        async fn lease_version(
            &self,
            _: WorkspaceId,
            resource: &str,
            version: u32,
        ) -> Result<Option<String>, OneError> {
            let keys = self.0.lock().unwrap();
            Ok(keys
                .get(resource)
                .filter(|(current, next)| *current == version || *next == Some(version))
                .map(|_| format!("key-{version}")))
        }

        async fn rotation(
            &self,
            _: WorkspaceId,
            resource: &str,
        ) -> Result<Option<KeyRotation>, OneError> {
            let keys = self.0.lock().unwrap();
            Ok(keys.get(resource).and_then(|(current, next)| {
                next.map(|to_version| KeyRotation {
                    from_version: *current,
                    to_version,
                })
            }))
        }

        async fn begin_rotation(
            &self,
            _: WorkspaceId,
            resource: &str,
        ) -> Result<KeyRotation, OneError> {
            let mut keys = self.0.lock().unwrap();
            let entry = keys
                .get_mut(resource)
                .ok_or_else(|| OneError::not_found("volume key"))?;
            let next = *entry.1.get_or_insert(entry.0 + 1);
            Ok(KeyRotation {
                from_version: entry.0,
                to_version: next,
            })
        }

        async fn end_rotation(
            &self,
            _: WorkspaceId,
            resource: &str,
            to_version: u32,
        ) -> Result<(), OneError> {
            let mut keys = self.0.lock().unwrap();
            let entry = keys.get_mut(resource).unwrap();
            if entry.1 == Some(to_version) {
                *entry = (to_version, None);
            }
            Ok(())
        }
    }

    /// Decision 21 / A-H13-5's flow: the target is asked for the rotation from the current version
    /// to the next; a failure leaves it under way and the next run asks for the same versions;
    /// once it ends, only the new version opens the volume.
    #[tokio::test]
    async fn a_rotation_begins_applies_and_ends_and_a_failed_one_is_finished_by_the_next() {
        let keys = Keys::default();
        let ws = WorkspaceId::new();
        assert_eq!(keys.lease(ws, "res_v", 1).await.unwrap(), "key-1");

        let asked = Mutex::new(Vec::new());
        let failed = rotate(&keys, ws, "res_v", Rotation::Rekey, |r, how| {
            asked.lock().unwrap().push((r, how));
            async { Err("the node is not linked".to_owned()) }
        })
        .await
        .unwrap_err();
        assert!(failed.to_string().contains("run it again"), "{failed}");
        // Under way: both versions open, the current one is still 1.
        assert_eq!(keys.lease(ws, "res_v", 1).await.unwrap(), "key-1");
        assert!(keys.lease_version(ws, "res_v", 2).await.unwrap().is_some());

        let done = rotate(
            &keys,
            ws,
            "res_v",
            Rotation::Reencrypt { rate_mibps: 50 },
            |r, how| {
                asked.lock().unwrap().push((r, how));
                async { Ok(()) }
            },
        )
        .await
        .unwrap();
        let both = asked.into_inner().unwrap();
        assert_eq!(both[0].0, both[1].0, "the retry asks for the same versions");
        assert_eq!(
            (done.from_version, done.to_version),
            (1, 2),
            "from the current version to the next"
        );
        assert_eq!(both[1].1, Rotation::Reencrypt { rate_mibps: 50 });
        assert_eq!(keys.lease(ws, "res_v", 1).await.unwrap(), "key-2");
        assert!(keys.lease_version(ws, "res_v", 1).await.unwrap().is_none());

        // A volume without a key has nothing to rotate.
        let none = rotate(&keys, ws, "res_none", Rotation::Rekey, |_, _| async {
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(none.to_string().contains("not found"), "{none}");
    }
}
