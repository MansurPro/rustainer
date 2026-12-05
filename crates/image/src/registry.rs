//! The registry client: ping, challenge, token, manifest, blobs.
//!
//! Every byte that arrives is verified against the digest that asked for
//! it. The `Docker-Content-Digest` header is never trusted — it is the
//! server telling us what it thinks it sent.

use std::io::Read;

use sha2::{Digest, Sha256};

use crate::reference::Reference;

/// The full Accept list, sent on **every** manifest request.
///
/// Content negotiation does not converge: registries disagree about what
/// they return for the same tag, and at least one makes tag→digest a
/// function of `(tag, Accept)`. Sending the same explicit list every time
/// is what makes the result reproducible.
const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
                      application/vnd.oci.image.manifest.v1+json, \
                      application/vnd.docker.distribution.manifest.list.v2+json, \
                      application/vnd.docker.distribution.manifest.v2+json";

const SCHEMA1: [&str; 2] = [
    "application/vnd.docker.distribution.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v1+prettyjws",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Http(String),
    #[error(
        "{registry} returned HTTP {status} for {what}{}",
        if body.is_empty() { String::new() } else { format!(": {body}") }
    )]
    Status {
        registry: String,
        status: u16,
        what: String,
        body: String,
    },
    #[error(
        "digest mismatch for {what}: asked for {expected}, the bytes hash to {actual}. \
         The registry sent something other than what was requested."
    )]
    DigestMismatch {
        what: String,
        expected: String,
        actual: String,
    },
    #[error(
        "this image is a Docker schema 1 manifest ({media_type}), which is deprecated and \
         is not implemented. Schema 1 manifests are signed, and the signature covers a \
         rearranged form of the document - so the bytes on the wire do not hash to the \
         digest the registry reports, and verifying them the ordinary way is impossible. \
         Pull a schema 2 or OCI image instead."
    )]
    Schema1 { media_type: String },
    #[error("the image has no build for {os}/{arch}")]
    NoPlatform { os: String, arch: String },
    #[error("parsing {what}: {source}")]
    Parse {
        what: String,
        #[source]
        source: serde_json::Error,
    },
}

/// What a manifest request returned, classified **by what arrived** rather
/// than by what was asked for.
///
/// The classification order has a spec basis and a CVE behind it:
/// manifests and indexes were once not self-describing, so one digest could
/// be read as either, and a changed `Content-Type` between two pulls of the
/// same bytes changed their meaning (CVE-2021-41190). Classify, then reject
/// schema 1, then verify, then parse — any other order rejects manifests a
/// major registry serves correctly.
#[derive(Debug)]
pub enum Fetched {
    Index(Index),
    Manifest(Manifest),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Descriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Platform {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub variant: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Index {
    #[serde(default)]
    pub manifests: Vec<Descriptor>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    /// Written on the way out, defaulted on the way in: a registry may
    /// put the media type only in the Content-Type header.
    #[serde(rename = "schemaVersion", default = "two")]
    pub schema_version: u32,
    #[serde(
        rename = "mediaType",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub media_type: String,
    pub config: Descriptor,
    #[serde(default)]
    pub layers: Vec<Descriptor>,
}

fn two() -> u32 {
    2
}

/// One repository of a Docker Hub namespace.
pub struct HubRepo {
    pub name: String,
    pub pulls: u64,
    /// The date only, `YYYY-MM-DD`.
    pub updated: String,
    pub private: bool,
}

/// The repositories of a Docker Hub namespace. This is Hub's own API,
/// not part of the registry protocol, which has no way to list a
/// namespace.
///
/// Without `creds` it is anonymous, which has two consequences: private
/// repositories are not in it, and **only the first hundred come back**:
/// Hub refuses an anonymous caller any further page ("pagination
/// offset too large for anonymous requests"). Most pulled first is the
/// ordering that makes a hundred the useful hundred.
///
/// With `creds` (`user:token`, a personal access token is enough) it
/// signs in first, and then private repositories are listed and every
/// page is followed.
pub fn hub_repositories(namespace: &str, creds: Option<&str>) -> Result<Vec<HubRepo>, String> {
    if namespace.is_empty()
        || !namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!("{namespace:?} is not a Docker Hub namespace"));
    }
    // Overridable so the test can stand a fake in for Hub; nothing else
    // should ever set it, since the token goes wherever it points.
    let base =
        std::env::var("RUSTAINER_HUB_URL").unwrap_or_else(|_| "https://hub.docker.com".into());
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .new_agent();
    let read = |resp: ureq::http::Response<ureq::Body>, url: &str| {
        let status = resp.status().as_u16();
        let mut body = Vec::new();
        resp.into_body()
            .into_reader()
            .take(8 * 1024 * 1024)
            .read_to_end(&mut body)
            .map_err(|e| format!("{url}: {e}"))?;
        let doc = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
        Ok::<_, String>((status, doc))
    };
    let token = match creds {
        None => None,
        Some(c) => {
            let (user, secret) = c
                .split_once(':')
                .ok_or("RUSTAINER_REGISTRY_AUTH must be user:token")?;
            let url = format!("{base}/v2/users/login");
            let resp = agent
                .post(&url)
                .header("Content-Type", "application/json")
                .send(
                    serde_json::json!({ "username": user, "password": secret })
                        .to_string()
                        .as_bytes(),
                )
                .map_err(|e| format!("{url}: {e}"))?;
            let (status, doc) = read(resp, &url)?;
            match doc["token"].as_str() {
                Some(t) if status == 200 => Some(t.to_owned()),
                // Never the body: an error page may echo what was sent.
                _ => {
                    return Err(format!(
                        "Docker Hub refused the sign-in for {user} (HTTP {status})"
                    ));
                }
            }
        }
    };
    let mut url = format!("{base}/v2/repositories/{namespace}/?page_size=100&ordering=pull_count");
    let mut repos = Vec::new();
    // ponytail: 50 pages is 5000 repositories; raise it for a namespace
    // that has more and someone who wants to scroll them.
    for _ in 0..50 {
        let mut req = agent.get(&url);
        if let Some(t) = &token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let (status, doc) = read(req.call().map_err(|e| format!("{url}: {e}"))?, &url)?;
        if status == 404 {
            return Err(format!("Docker Hub has no namespace called {namespace}"));
        }
        if !(200..300).contains(&status) {
            return Err(format!("{url}: HTTP {status}"));
        }
        repos.extend(
            doc["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    Some(HubRepo {
                        name: r["name"].as_str()?.to_owned(),
                        pulls: r["pull_count"].as_u64().unwrap_or(0),
                        updated: r["last_updated"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(10)
                            .collect(),
                        private: r["is_private"].as_bool().unwrap_or(false),
                    })
                }),
        );
        // The next page is followed only when signed in (anonymous
        // callers are refused it) and only on the host we signed in to:
        // the token must not follow a link somewhere else.
        match doc["next"].as_str() {
            Some(next) if token.is_some() && next.starts_with(&base) => url = next.to_owned(),
            _ => break,
        }
    }
    Ok(repos)
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ImageConfig {
    /// When the image says it was built. Optional in the spec and absent
    /// from reproducible builds, so nothing may depend on it.
    #[serde(default)]
    pub created: Option<String>,
    /// The CPU the image's programs are built for, as Go names it.
    /// Absent from some images that are nothing but files.
    #[serde(default)]
    pub architecture: Option<String>,
    #[serde(default)]
    pub rootfs: RootFs,
    #[serde(default)]
    pub config: Option<ConfigSection>,
    /// How the image was built, one entry per instruction. Optional,
    /// and informational only: nothing here is trusted to be true.
    #[serde(default)]
    pub history: Vec<History>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct History {
    #[serde(default)]
    pub created_by: Option<String>,
    /// Set for instructions that changed only metadata (`ENV`, `CMD`).
    #[serde(default)]
    pub empty_layer: bool,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct RootFs {
    #[serde(default, rename = "diff_ids")]
    pub diff_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct ConfigSection {
    #[serde(default, rename = "Env")]
    pub env: Option<Vec<String>>,
    #[serde(default, rename = "Entrypoint")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, rename = "Cmd")]
    pub cmd: Option<Vec<String>>,
    #[serde(default, rename = "WorkingDir")]
    pub working_dir: Option<String>,
    #[serde(default, rename = "User")]
    pub user: Option<String>,
    #[serde(default, rename = "Healthcheck")]
    pub healthcheck: Option<HealthConfig>,
    #[serde(default, rename = "Volumes")]
    pub volumes: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, rename = "StopSignal")]
    pub stop_signal: Option<String>,
    #[serde(default, rename = "OnBuild")]
    pub on_build: Option<Vec<String>>,
}

/// `HEALTHCHECK`, as an image config spells it: `Test` begins with
/// `CMD`, `CMD-SHELL` or `NONE`, and the times are nanoseconds.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct HealthConfig {
    #[serde(default, rename = "Test")]
    pub test: Option<Vec<String>>,
    #[serde(default, rename = "Interval")]
    pub interval: Option<u64>,
    #[serde(default, rename = "Retries")]
    pub retries: Option<u64>,
}

pub struct Client {
    agent: ureq::Agent,
    token: Option<String>,
    /// `user:password`, for registries that will not hand out a push
    /// token to nobody - which is all of them. Supplied by the caller
    /// from a flag or the environment; never read from a file, and never
    /// logged.
    credentials: Option<String>,
    /// What the token was taken out for. A pull token is not a push
    /// token, and a registry that issued one will reject the other with
    /// a 401 that looks exactly like "you are not logged in".
    scope: &'static str,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Self {
            // A 401 is not an error here, it is the first half of the
            // authentication protocol - and we need its headers to find the
            // realm. With the default configuration ureq turns it into an
            // `Error` that carries no response, leaving nothing to read the
            // challenge from.
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .build()
                .new_agent(),
            token: None,
            credentials: None,
            scope: "pull",
        }
    }

    /// A client carrying RUSTAINER_REGISTRY_AUTH when `r` is on Docker
    /// Hub, and nothing otherwise.
    // ponytail: one credential, so reads send it to Docker Hub only -
    // a per-registry credential file when someone has two registries.
    pub fn for_reading(r: &Reference) -> Self {
        let creds = std::env::var("RUSTAINER_REGISTRY_AUTH")
            .ok()
            .filter(|c| !c.is_empty() && r.endpoint() == "registry-1.docker.io");
        Self::new().with_credentials(creds)
    }

    /// Supply `user:password` for the token exchange.
    pub fn with_credentials(mut self, creds: Option<String>) -> Self {
        self.credentials = creds;
        self
    }

    /// Ask for push rights in the next token exchange.
    pub fn for_push(mut self) -> Self {
        self.scope = "pull,push";
        self
    }

    /// The tags a repository has, as the registry lists them.
    ///
    /// One page of them: registries paginate with a `Link` header and
    /// some repositories have tens of thousands of tags, so this asks
    /// for a bounded number and says nothing about the rest.
    pub fn tags(&mut self, r: &Reference) -> Result<Vec<String>, Error> {
        let url = format!("{}/v2/{}/tags/list?n=1000", r.base_url(), r.name);
        let (body, _) = self.get(r, &url, "application/json", "the tag list")?;
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        Ok(doc["tags"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Fetch a manifest or index, verified.
    pub fn manifest(&mut self, r: &Reference) -> Result<(Fetched, String, Vec<u8>), Error> {
        let url = format!(
            "{}/v2/{}/manifests/{}",
            r.base_url(),
            r.name,
            r.manifest_ref()
        );
        let (body, content_type) = self.get(r, &url, ACCEPT, "the manifest")?;

        // 1. Classify, and reject schema 1 BEFORE hashing. Its signature
        //    covers a rearranged document, so the bytes never hash to the
        //    reported digest and a verifier that hashes first reports a
        //    mismatch instead of the real problem.
        let in_doc: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let media = in_doc
            .get("mediaType")
            .and_then(|m| m.as_str())
            .unwrap_or(&content_type)
            .to_owned();
        if SCHEMA1.contains(&media.as_str())
            || in_doc.get("schemaVersion").and_then(|v| v.as_u64()) == Some(1)
        {
            return Err(Error::Schema1 { media_type: media });
        }

        // 2. Verify, if we asked by digest. A tag has nothing to check
        //    against; the digest we compute becomes the image's identity.
        let actual = sha256_hex(&body);
        if let Some(want) = &r.digest
            && *want != actual
        {
            return Err(Error::DigestMismatch {
                what: "the manifest".into(),
                expected: want.clone(),
                actual,
            });
        }
        let digest = sha256_hex(&body);

        // 3. Parse, by what the document says it is.
        let fetched = if media.contains("manifest.list") || media.contains("image.index") {
            Fetched::Index(
                serde_json::from_slice(&body).map_err(|source| Error::Parse {
                    what: "the index".into(),
                    source,
                })?,
            )
        } else {
            Fetched::Manifest(
                serde_json::from_slice(&body).map_err(|source| Error::Parse {
                    what: "the manifest".into(),
                    source,
                })?,
            )
        };
        Ok((fetched, digest, body))
    }

    /// Fetch a manifest by digest, verifying it is the one asked for.
    pub fn manifest_by_digest(&mut self, r: &Reference, digest: &str) -> Result<Manifest, Error> {
        let mut by_digest = r.clone();
        by_digest.digest = Some(digest.to_owned());
        match self.manifest(&by_digest)? {
            (Fetched::Manifest(m), _, _) => Ok(m),
            (Fetched::Index(_), _, _) => Err(Error::Parse {
                what: "a platform manifest".into(),
                source: serde::de::Error::custom("the registry returned another index"),
            }),
        }
    }

    /// Fetch a blob, verifying its digest as it streams.
    pub fn blob(&mut self, r: &Reference, digest: &str) -> Result<Vec<u8>, Error> {
        let url = format!("{}/v2/{}/blobs/{}", r.base_url(), r.name, digest);
        let (body, _) = self.get(r, &url, "*/*", "a blob")?;
        let actual = sha256_hex(&body);
        if actual != digest {
            return Err(Error::DigestMismatch {
                what: format!("blob {digest}"),
                expected: digest.to_owned(),
                actual,
            });
        }
        Ok(body)
    }

    /// Fetch a blob straight to a file, verifying its digest as it
    /// streams: for the ones too large to hold in memory. Written
    /// beside `dest` and renamed, so a file at `dest` is a whole one.
    ///
    /// Uses the token a preceding [`Client::manifest`] call obtained.
    pub fn blob_to_file(
        &mut self,
        r: &Reference,
        digest: &str,
        dest: &std::path::Path,
    ) -> Result<(), Error> {
        let url = format!("{}/v2/{}/blobs/{}", r.base_url(), r.name, digest);
        let mut req = self.agent.get(&url);
        if let Some(t) = &self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let resp = req.call().map_err(|e| Error::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::Status {
                registry: r.endpoint(),
                status,
                what: "a blob".into(),
                body: String::new(),
            });
        }
        let io = |e: std::io::Error| Error::Http(format!("{}: {e}", dest.display()));
        let partial = dest.with_extension("partial");
        let mut reader = HashingReader::new(resp.into_body().into_reader());
        let mut file = std::fs::File::create(&partial).map_err(io)?;
        let copied = std::io::copy(&mut reader, &mut file);
        let actual = reader.digest();
        if copied.is_err() || actual != digest {
            let _ = std::fs::remove_file(&partial);
            copied.map_err(io)?;
            return Err(Error::DigestMismatch {
                what: format!("blob {digest}"),
                expected: digest.to_owned(),
                actual,
            });
        }
        std::fs::rename(&partial, dest).map_err(io)
    }

    /// One request, with lazy authentication.
    ///
    /// `GET /v2/` is skipped: `mcr.microsoft.com` never challenges and Hub
    /// always does, so handling the 401 on the real request is the only
    /// shape that covers both — and it saves a round trip.
    fn get(
        &mut self,
        r: &Reference,
        url: &str,
        accept: &str,
        what: &str,
    ) -> Result<(Vec<u8>, String), Error> {
        for attempt in 0..2 {
            let mut req = self.agent.get(url).header("Accept", accept);
            if let Some(t) = &self.token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req.call().map_err(|e| Error::Http(e.to_string()))?;
            let status = resp.status().as_u16();

            if status == 401 && attempt == 0 {
                let challenge = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                self.authenticate(r, &challenge)?;
                continue;
            }
            if !(200..300).contains(&status) {
                let mut body = Vec::new();
                let _ = resp.into_body().into_reader().read_to_end(&mut body);
                let body = String::from_utf8_lossy(&body).chars().take(300).collect();
                return Err(Error::Status {
                    registry: r.endpoint(),
                    status,
                    what: what.to_owned(),
                    body,
                });
            }

            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let mut body = Vec::new();
            resp.into_body()
                .into_reader()
                .read_to_end(&mut body)
                .map_err(|e| Error::Http(e.to_string()))?;
            return Ok((body, content_type));
        }
        Err(Error::Http("authentication did not converge".into()))
    }

    /// Is this blob already there?
    ///
    /// Asked first for every blob, because a push that re-uploads layers
    /// the registry already has is a push that takes minutes instead of
    /// seconds - and for a `FROM alpine` image, every layer but one is
    /// already there.
    pub fn blob_exists(&mut self, r: &Reference, digest: &str) -> Result<bool, Error> {
        let url = format!("{}/v2/{}/blobs/{}", r.base_url(), r.name, digest);
        for attempt in 0..2 {
            let mut req = self.agent.head(&url);
            if let Some(t) = &self.token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req.call().map_err(|e| Error::Http(e.to_string()))?;
            let status = resp.status().as_u16();
            if status == 401 && attempt == 0 {
                let challenge = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                self.authenticate(r, &challenge)?;
                continue;
            }
            return Ok((200..300).contains(&status));
        }
        Ok(false)
    }

    /// Upload one blob, monolithically.
    ///
    /// Two requests, which is what the distribution spec calls the
    /// monolithic upload: `POST` to start a session and read the
    /// `Location` it hands back, then `PUT` the bytes to that location
    /// with `?digest=`. Chunked uploads exist for resuming a large layer
    /// over a bad link and are deliberately not implemented - the
    /// failure mode they fix is "upload it again", which is survivable.
    ///
    /// The `Location` is used EXACTLY as given, including its query
    /// string, and resolved against the base URL when it is relative.
    /// Registries differ here: some return an absolute URL on another
    /// host, some return a path, and some embed a session token in the
    /// query that is lost if the URL is rebuilt rather than appended to.
    /// Returns whether anything was actually uploaded, so the caller can
    /// say which. "pushing" printed for a blob that was skipped is a
    /// progress report that lies about where the time went.
    pub fn push_blob(&mut self, r: &Reference, digest: &str, bytes: &[u8]) -> Result<bool, Error> {
        if self.blob_exists(r, digest)? {
            return Ok(false);
        }
        let start = format!("{}/v2/{}/blobs/uploads/", r.base_url(), r.name);
        let location = {
            let mut req = self.agent.post(&start).header("Content-Length", "0");
            if let Some(t) = &self.token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req
                .send(&[][..])
                .map_err(|e| Error::Http(format!("starting an upload: {e}")))?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(Error::Status {
                    registry: r.endpoint(),
                    status,
                    what: "starting a blob upload".into(),
                    body: String::new(),
                });
            }
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::Http("the registry accepted an upload but gave no Location".into())
                })?
        };
        let url = if location.starts_with("http") {
            location
        } else {
            format!("{}{}", r.base_url(), location)
        };
        let sep = if url.contains('?') { '&' } else { '?' };
        let put = format!("{url}{sep}digest={digest}");

        let mut req = self
            .agent
            .put(&put)
            .header("Content-Type", "application/octet-stream");
        if let Some(t) = &self.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let resp = req
            .send(bytes)
            .map_err(|e| Error::Http(format!("uploading a blob: {e}")))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let mut body = Vec::new();
            let _ = resp.into_body().into_reader().read_to_end(&mut body);
            return Err(Error::Status {
                registry: r.endpoint(),
                status,
                what: format!("uploading blob {digest}"),
                body: String::from_utf8_lossy(&body).chars().take(300).collect(),
            });
        }
        Ok(true)
    }

    /// Upload the manifest, which is what makes the tag exist.
    ///
    /// Last, always. A manifest naming blobs the registry does not have
    /// is a tag that resolves to a broken image, and some registries
    /// accept it rather than checking.
    pub fn push_manifest(
        &mut self,
        r: &Reference,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<String, Error> {
        let tag = r.tag.clone();
        self.push_manifest_as(r, &tag, media_type, bytes)
    }

    /// Upload a manifest under `name`: a tag, or the manifest's own
    /// digest, which is how the members of a multi-platform image are
    /// put in a repository without a tag each.
    pub fn push_manifest_as(
        &mut self,
        r: &Reference,
        name: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<String, Error> {
        let url = format!("{}/v2/{}/manifests/{name}", r.base_url(), r.name);
        for attempt in 0..2 {
            let mut req = self.agent.put(&url).header("Content-Type", media_type);
            if let Some(t) = &self.token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req
                .send(bytes)
                .map_err(|e| Error::Http(format!("uploading the manifest: {e}")))?;
            let status = resp.status().as_u16();
            if status == 401 && attempt == 0 {
                let challenge = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                self.authenticate(r, &challenge)?;
                continue;
            }
            if !(200..300).contains(&status) {
                let mut body = Vec::new();
                let _ = resp.into_body().into_reader().read_to_end(&mut body);
                return Err(Error::Status {
                    registry: r.endpoint(),
                    status,
                    what: "uploading the manifest".into(),
                    body: String::from_utf8_lossy(&body).chars().take(300).collect(),
                });
            }
            return Ok(sha256_hex(bytes));
        }
        Err(Error::Http("authentication did not converge".into()))
    }

    fn authenticate(&mut self, r: &Reference, challenge: &str) -> Result<(), Error> {
        let realm = challenge_field(challenge, "realm").unwrap_or_else(|| {
            // mcr.microsoft.com never challenges at all; if something else
            // 401s without a realm, the registry's own /token is the only
            // sensible guess.
            format!("{}/token", r.base_url())
        });
        let service = challenge_field(challenge, "service").unwrap_or_else(|| r.endpoint());

        // The scope is synthesised, NOT echoed. A challenge's scope is not
        // reliably about the resource asked for: ghcr.io returns the
        // literal placeholder `repository:user/image:pull`, and
        // public.ecr.aws returns `scope="aws"`. A client that echoes it
        // back requests a token for a repository called `user/image`.
        let scope = format!("repository:{}:{}", r.name, self.scope);
        let token_url = format!("{realm}?service={service}&scope={scope}");

        let fetch = |creds: Option<&String>| {
            let mut req = self.agent.get(&token_url);
            if let Some(creds) = creds {
                // Basic, over the TLS the base_url already insists on for
                // anything that is not loopback.
                req = req.header(
                    "Authorization",
                    &format!("Basic {}", base64(creds.as_bytes())),
                );
            }
            req.call()
                .map_err(|e| Error::Http(format!("fetching a token from {realm}: {e}")))
        };
        let mut resp = fetch(self.credentials.as_ref())?;
        // A pull with credentials the registry refuses goes on without
        // them: the one credential in the environment may belong to a
        // different registry, and that must not break public pulls. A
        // private repository then fails with the registry's own 401.
        if resp.status().as_u16() == 401 && self.credentials.is_some() && self.scope == "pull" {
            resp = fetch(None)?;
        }
        if !(200..300).contains(&resp.status().as_u16()) {
            return Err(Error::Status {
                registry: r.endpoint(),
                status: resp.status().as_u16(),
                what: "an authentication token".into(),
                body: String::new(),
            });
        }
        let mut raw = Vec::new();
        resp.into_body()
            .into_reader()
            .read_to_end(&mut raw)
            .map_err(|e| Error::Http(format!("reading the token response: {e}")))?;
        let body: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|e| Error::Http(format!("parsing the token response: {e}")))?;
        let token = body
            .get("token")
            .or_else(|| body.get("access_token"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| Error::Http("the token response contained no token".into()))?;
        self.token = Some(token.to_owned());
        Ok(())
    }
}

/// Whether `server` accepts `creds` (`user:password`): what `docker
/// login` asks before the client keeps them.
///
/// The registry's own sign-in, not a guess: `/v2/` is asked, and its
/// challenge answered - with the credentials themselves for Basic, or
/// at the token service it names for Bearer. A registry that asks for
/// nothing accepts anyone, and that is said too.
pub fn check_login(server: &str, creds: &str) -> Result<(), String> {
    let host = server
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .filter(|h| !h.is_empty())
        .unwrap_or("docker.io");
    let r = Reference::parse(&format!("{host}/login"))?;
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .new_agent();
    let url = format!("{}/v2/", r.base_url());
    let basic = format!("Basic {}", base64(creds.as_bytes()));
    let first = agent.get(&url).call().map_err(|e| format!("{url}: {e}"))?;
    if first.status().as_u16() != 401 {
        return match first.status().as_u16() {
            200..300 => Ok(()),
            other => Err(format!("{url}: HTTP {other}")),
        };
    }
    let challenge = first
        .headers()
        .get("www-authenticate")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();
    // Never the body in an error: a page may echo what was sent.
    let refused = |status: u16| format!("{host} refused the sign-in (HTTP {status})");
    if !challenge.to_ascii_lowercase().starts_with("bearer") {
        let again = agent
            .get(&url)
            .header("Authorization", &basic)
            .call()
            .map_err(|e| format!("{url}: {e}"))?;
        return match again.status().as_u16() {
            200..300 => Ok(()),
            other => Err(refused(other)),
        };
    }
    let realm =
        challenge_field(&challenge, "realm").ok_or("the registry names no token service")?;
    // The password goes where the registry points, so only over TLS -
    // or to this machine, which is how a test registry is run.
    if !realm.starts_with("https://") && !url.starts_with("http://") {
        return Err(format!(
            "{host} asks for the password over plain HTTP; not sent"
        ));
    }
    let service = challenge_field(&challenge, "service").unwrap_or_else(|| r.endpoint());
    let token_url = format!("{realm}?service={service}");
    let resp = agent
        .get(&token_url)
        .header("Authorization", &basic)
        .call()
        .map_err(|e| format!("{realm}: {e}"))?;
    match resp.status().as_u16() {
        200..300 => Ok(()),
        other => Err(refused(other)),
    }
}

/// `docker search`: Docker Hub's repositories matching `term`, as the
/// Docker API lists them.
pub fn hub_search(term: &str, limit: u64) -> Result<Vec<serde_json::Value>, String> {
    let base =
        std::env::var("RUSTAINER_HUB_URL").unwrap_or_else(|_| "https://hub.docker.com".into());
    // A term is a few words: anything else is not put into a URL.
    let query: String = term
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_./".contains(*c))
        .collect();
    if query.is_empty() {
        return Err("nothing to search for".into());
    }
    let url = format!(
        "{base}/v2/search/repositories/?query={query}&page_size={}",
        limit.clamp(1, 100)
    );
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .new_agent();
    let resp = agent.get(&url).call().map_err(|e| format!("{url}: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("{url}: HTTP {status}"));
    }
    let mut body = Vec::new();
    resp.into_body()
        .into_reader()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|e| format!("{url}: {e}"))?;
    let doc = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
    Ok(doc["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            serde_json::json!({
                "name": r["repo_name"].as_str().unwrap_or("").trim_start_matches("library/"),
                "description": r["short_description"].as_str().unwrap_or(""),
                "star_count": r["star_count"].as_u64().unwrap_or(0),
                "is_official": r["is_official"] == true,
                "is_automated": false,
            })
        })
        .collect())
}

/// Pull `name="value"` out of a `WWW-Authenticate` header.
/// Base64, for one `Authorization: Basic` header.
///
/// Sixteen lines rather than a dependency: this is the only place the
/// whole engine needs it, and a crate whose job is an alphabet is a crate
/// whose advisories we would track forever.
fn base64(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        out.push(A[(n >> 18 & 63) as usize] as char);
        out.push(A[(n >> 12 & 63) as usize] as char);
        out.push(if c.len() > 1 {
            A[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            A[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn challenge_field(challenge: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = challenge.find(&needle)? + needle.len();
    let rest = &challenge[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// Pick the manifest for this machine.
///
/// Both sides are normalised before comparing, and `architecture ==
/// "unknown"` is dropped: attestation manifests use it, and a client that
/// does not skip them can select one and then fail to find any layers.
pub fn select_platform<'a>(
    index: &'a Index,
    os: &str,
    arch: &str,
) -> Result<&'a Descriptor, Error> {
    let want_arch = normalise_arch(arch);
    let found = index.manifests.iter().find(|d| {
        let Some(p) = &d.platform else { return false };
        if p.architecture == "unknown" || p.os == "unknown" {
            return false;
        }
        p.os == os && normalise_arch(&p.architecture) == want_arch
    });
    found.ok_or_else(|| Error::NoPlatform {
        os: os.to_owned(),
        arch: want_arch,
    })
}

pub fn normalise_arch(a: &str) -> String {
    match a {
        "x86_64" | "amd64" => "amd64".into(),
        "aarch64" | "arm64" => "arm64".into(),
        other => other.to_owned(),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("sha256:{:x}", h.finalize())
}

/// Hash a reader as it is consumed, for the uncompressed `diff_id`.
pub struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }
    pub fn digest(self) -> String {
        format!("sha256:{:x}", self.hasher.finalize())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_parsed_for_realm_and_service_only() {
        let c = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io""#;
        assert_eq!(
            challenge_field(c, "realm").as_deref(),
            Some("https://auth.docker.io/token")
        );
        assert_eq!(
            challenge_field(c, "service").as_deref(),
            Some("registry.docker.io")
        );

        // ghcr.io returns a literal placeholder scope, and public.ecr.aws
        // returns "aws". Echoing either back asks for a token to the wrong
        // repository, which is why the scope is synthesised instead.
        let ghcr = r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:user/image:pull""#;
        assert_eq!(
            challenge_field(ghcr, "scope").as_deref(),
            Some("repository:user/image:pull"),
            "this is the placeholder we deliberately ignore"
        );
        assert_eq!(challenge_field("Bearer", "realm"), None);
    }

    #[test]
    fn the_accept_list_is_sent_in_full_and_never_varies() {
        // At least one registry makes tag -> digest a function of
        // (tag, Accept). Varying the list changes which image you get.
        for t in [
            "oci.image.index.v1+json",
            "oci.image.manifest.v1+json",
            "docker.distribution.manifest.list.v2+json",
            "docker.distribution.manifest.v2+json",
        ] {
            assert!(ACCEPT.contains(t), "{t} missing from the Accept list");
        }
    }

    #[test]
    fn architectures_are_normalised_on_both_sides() {
        assert_eq!(normalise_arch("x86_64"), "amd64");
        assert_eq!(normalise_arch("amd64"), "amd64");
        assert_eq!(normalise_arch("aarch64"), "arm64");
        assert_eq!(normalise_arch("arm64"), "arm64");
    }

    fn index_json() -> Index {
        serde_json::from_str(
            r#"{"manifests":[
                {"mediaType":"m","digest":"sha256:a","size":1,
                 "platform":{"os":"linux","architecture":"amd64"}},
                {"mediaType":"m","digest":"sha256:b","size":1,
                 "platform":{"os":"linux","architecture":"arm64"}},
                {"mediaType":"m","digest":"sha256:c","size":1,
                 "platform":{"os":"unknown","architecture":"unknown"}}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn platform_selection_normalises_before_comparing() {
        let idx = index_json();
        assert_eq!(
            select_platform(&idx, "linux", "x86_64").unwrap().digest,
            "sha256:a"
        );
        assert_eq!(
            select_platform(&idx, "linux", "aarch64").unwrap().digest,
            "sha256:b"
        );
    }

    #[test]
    fn an_attestation_manifest_is_never_selected() {
        // architecture "unknown" marks an attestation. Selecting one finds
        // no layers and fails much later, somewhere confusing.
        let idx = index_json();
        assert!(select_platform(&idx, "unknown", "unknown").is_err());
    }

    #[test]
    fn an_absent_platform_is_a_clear_error() {
        let idx = index_json();
        let e = select_platform(&idx, "linux", "riscv64").unwrap_err();
        assert!(e.to_string().contains("riscv64"));
    }

    #[test]
    fn the_schema1_refusal_explains_why_it_cannot_be_verified() {
        let e = Error::Schema1 {
            media_type: SCHEMA1[0].into(),
        };
        let s = e.to_string();
        assert!(s.contains("signature"), "{s}");
        assert!(s.contains("schema 2"), "{s}");
    }

    #[test]
    fn digests_are_computed_the_way_the_registry_names_them() {
        assert_eq!(
            sha256_hex(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn the_hashing_reader_digests_what_it_passes_through() {
        let mut r = HashingReader::new(&b"hello"[..]);
        let mut out = Vec::new();
        std::io::copy(&mut r, &mut out).unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(r.digest(), sha256_hex(b"hello"));
    }
}
