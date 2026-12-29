//! Manifest registration and content-addressed asset batches. The account
//! credential never goes to the bucket upload endpoint.

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine, engine::general_purpose::STANDARD};
use ever_app_package::{PackageFile, media_type_of};
use ever_one_edge_cloud_api::{Operation, ProviderError as Error};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::client::Api;

#[derive(Deserialize)]
struct Session {
    jwt: String,
    buckets: Vec<Vec<String>>,
}

const INVALID: Error = Error::Refused("invalid asset session");

fn token(s: &str) -> bool {
    (1..=16_384).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

impl Api<'_> {
    pub(super) async fn assets(&self, files: &[PackageFile<'_>]) -> Result<String, Error> {
        let mut manifest = BTreeMap::new();
        let mut by_hash = BTreeMap::new();
        for file in files {
            // The provider accepts at most 32 hex characters. Include the
            // serving type so identical bytes never inherit a different MIME.
            let mime = media_type_of(&file.path);
            let digest = Sha256::new()
                .chain_update(mime)
                .chain_update([0])
                .chain_update(file.bytes)
                .finalize();
            let hash = hex::encode(&digest[..16]);
            let entry = json!({"size":file.bytes.len(),"hash":hash});
            manifest.insert(format!("/{}", file.path), entry);
            if let Some(other) = by_hash.insert(hash, (mime, file.bytes))
                && other != (mime, file.bytes)
            {
                return Err(Error::Conflict("asset hash collision"));
            }
        }
        let request = self
            .provider
            .http
            .post(format!("{}/assets-upload-session", self.script))
            .json(&json!({"manifest":manifest}));
        let (_, reply) = self.send(Operation::Assets, request, None).await?;
        let session: Session = serde_json::from_value(reply).map_err(|_| INVALID)?;
        if !token(&session.jwt) {
            return Err(INVALID);
        }
        if session.buckets.is_empty() {
            return Ok(session.jwt);
        }

        // Check the whole response before sending any bytes. Previously cached
        // hashes need not be requested. Nothing else is uploadable.
        let mut seen = BTreeSet::new();
        for bucket in &session.buckets {
            if bucket.is_empty()
                || bucket
                    .iter()
                    .any(|hash| !by_hash.contains_key(hash) || !seen.insert(hash))
            {
                return Err(INVALID);
            }
        }
        for (index, bucket) in session.buckets.iter().enumerate() {
            let mut form = Form::new();
            for hash in bucket {
                let (mime, bytes) = by_hash.get(hash).ok_or(INVALID)?;
                let file = Part::text(STANDARD.encode(bytes))
                    .file_name(hash.clone())
                    .mime_str(mime)
                    .map_err(|_| INVALID)?;
                form = form.part(hash.clone(), file);
            }
            let request = self
                .provider
                .http
                .post(format!("{}/assets/upload?base64=true", self.root))
                .multipart(form);
            let (status, reply) = self
                .send(Operation::Assets, request, Some(&session.jwt))
                .await?;
            if index + 1 == session.buckets.len() {
                if status != 201 {
                    return Err(INVALID);
                }
                return reply["jwt"]
                    .as_str()
                    .filter(|s| token(s))
                    .map(str::to_owned)
                    .ok_or(INVALID);
            }
            if status != 202 || !reply.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(INVALID);
            }
        }
        Err(INVALID)
    }
}
