//! `agent bucket` — copie un bucket S3 dans un dépôt au format restic et le restaure de nouveau,
//! sans jamais écrire le contenu d'un objet sur le disque du Pod (#206).
//!
//! Conception (contrat : ./bucket.sdd) :
//! - la copie travaille sur `Arc<dyn BucketStore>` : un petit trait interne (listing paginé,
//!   head, get en flux, put simple, multipart), réalisé en production par le SDK officiel
//!   `aws-sdk-s3` (path-style, clés transmises telles quelles) et par un faux en mémoire dans
//!   les tests (clés brutes, injecteurs de pannes : disparition, troncature) ;
//! - le dépôt rustic est construit depuis une chaîne : `RUSTIC_REPOSITORY` (mot de passe
//!   `RUSTIC_PASSWORD`), les tests un dépôt local dans un `tempfile` ;
//! - chaque objet est rangé sous un chemin dérivé de l'empreinte SHA-256 de sa clé
//!   (`objects/<2 premiers caractères>/<empreinte>`) : les clés hostiles (`a` et `a/b`,
//!   clé finissant par `/`, contenant `..`, dépassant 255 octets) se restaurent à
//!   l'identique ;
//! - le snapshot contient un manifeste `manifest.json` : clé → chemin, taille, `ETag`,
//!   Content-Type, Content-Disposition, Content-Encoding, Cache-Control, métadonnées
//!   utilisateur ;
//! - un objet dont la taille et la date sont inchangées depuis le snapshot parent du même
//!   `--host` n'est pas relu : son entrée du manifeste parent est reprise ;
//! - en cas d'échec, le snapshot qui vient d'être écrit est supprimé avant de sortir :
//!   aucun snapshot partiel ne peut être restauré.
//!
//! Environnement : `BUCKET_ENDPOINT`, `BUCKET_REGION`, `BUCKET_NAME`,
//! `BUCKET_ACCESS_KEY_ID`, `BUCKET_SECRET_ACCESS_KEY`, `RUSTIC_REPOSITORY`,
//! `RUSTIC_PASSWORD`, `BUCKET_READ_CONCURRENCY`, `BUCKET_WRITE_CONCURRENCY`,
//! `BUCKET_PART_SIZE` (Mio, borné à 10 Mio).

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::{Read, Write as _},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use aws_sdk_s3::{
    Client,
    config::{
        BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
        StalledStreamProtectionConfig,
    },
    error::ProvideErrorMetadata as _,
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart},
};
use aws_smithy_http_client::{
    Builder as S3HttpClientBuilder,
    tls::{self, Provider as TlsProvider},
};
use aws_smithy_types::{retry::RetryConfig, timeout::TimeoutConfig};
use bytes::{Bytes, BytesMut};
use clap::{Args, Subcommand};
use common::{Error, Result};
use futures_util::{StreamExt, stream::FuturesOrdered};
use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, ConfigOptions, Credentials as RusticCredentials, ErrorKind, KeyOptions, NoProgressBars,
    ReadSource, ReadSourceEntry, ReadSourceOpen, Repository, RepositoryOptions, RusticError, RusticResult,
    SnapshotGroupCriterion, SnapshotOptions, StringList, TreeId, jiff,
    repofile::{Metadata, Node, NodeType, SnapshotFile},
};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// ---------------------------------------------------------------------------
// Réglages (environnement uniquement, jamais en argument)
// ---------------------------------------------------------------------------

/// Accès au bucket S3 source (sauvegarde) ou cible (restauration).
#[derive(Debug, Clone)]
pub struct Settings {
    /// Endpoint HTTP(S) du serveur S3.
    pub endpoint: String,
    /// Région du bucket.
    pub region: String,
    /// Nom du bucket.
    pub bucket: String,
    /// Clé d'accès.
    pub access_key_id: String,
    /// Clé secrète.
    pub secret_access_key: String,
}

/// Dépôt rustic : chaîne de connexion et mot de passe.
#[derive(Debug, Clone)]
pub struct RepositorySettings {
    /// Chaîne du dépôt, par exemple `rclone:backup:<chemin>/buckets`.
    pub repository: String,
    /// Mot de passe du dépôt.
    pub password: String,
}

/// Bornes de débit et taille des parts multipart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Lectures simultanées (HEAD et GET de contenu).
    pub read_concurrency: usize,
    /// Écritures simultanées (objets restaurés à la fois).
    pub write_concurrency: usize,
    /// Taille d'une part multipart réglée, au plus 10 Mio ; agrandie au strict
    /// nécessaire pour qu'un objet tienne dans 10 000 parts.
    pub part_size: usize,
}

/// Mio, comme demandé par la spec : une part de multipart d'au plus 10 Mio.
pub const MAX_PART_SIZE: usize = 10 * 1024 * 1024;
/// S3 refuse les parts non finales sous 5 Mio.
pub const MIN_PART_SIZE: usize = 5 * 1024 * 1024;
/// S3 bore un objet à 10 000 parts multipart.
const MAX_PARTS: usize = 10_000;

/// Taille de part d'un objet de `size` octets : la taille réglée, agrandie au
/// strict nécessaire pour que l'objet tienne dans `MAX_PARTS` parts (Must de
/// bucket.sdd, Scenario « objet de plus de 10 000 parts »).
fn part_size_for(size: u64, configured: usize) -> usize {
    let max_parts = u64::try_from(MAX_PARTS).unwrap_or(u64::MAX);
    let needed = usize::try_from(size.div_ceil(max_parts)).unwrap_or(usize::MAX);
    configured.max(needed)
}
const DEFAULT_CONCURRENCY: usize = 4;
/// Délai de connexion : la lecture et l'écriture d'un objet ne sont bornées
/// par aucun délai global, seuls la connexion et un flux arrêté le sont.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Délai de grâce du flux arrêté : large, le consommateur rustic peut être lent.
const STALLED_STREAM_GRACE: Duration = Duration::from_secs(300);

fn env_required(name: &str, id: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Other(format!("{id} environment variable `{name}` is not set")))
}

fn env_usize(name: &str, default: usize, id: &str) -> Result<usize> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => value.parse().map_err(|_| {
            Error::Other(format!(
                "{id} environment variable `{name}` is not a number: {value}"
            ))
        }),
        _ => Ok(default),
    }
}

/// Lit les accès bucket depuis l'environnement.
///
/// # Errors
///
/// `AGT-BUCKET-001` si une des cinq variables `BUCKET_*` manque ou est vide.
pub fn settings_from_env() -> Result<Settings> {
    Ok(Settings {
        endpoint: env_required("BUCKET_ENDPOINT", "AGT-BUCKET-001")?,
        region: env_required("BUCKET_REGION", "AGT-BUCKET-001")?,
        bucket: env_required("BUCKET_NAME", "AGT-BUCKET-001")?,
        access_key_id: env_required("BUCKET_ACCESS_KEY_ID", "AGT-BUCKET-001")?,
        secret_access_key: env_required("BUCKET_SECRET_ACCESS_KEY", "AGT-BUCKET-001")?,
    })
}

/// Lit le dépôt depuis l'environnement (`RUSTIC_REPOSITORY`, `RUSTIC_PASSWORD`).
///
/// # Errors
///
/// `AGT-BUCKET-002` si une des deux variables manque ou est vide.
pub fn repository_from_env() -> Result<RepositorySettings> {
    Ok(RepositorySettings {
        repository: env_required("RUSTIC_REPOSITORY", "AGT-BUCKET-002")?,
        password: env_required("RUSTIC_PASSWORD", "AGT-BUCKET-002")?,
    })
}

/// Lit les bornes de débit depuis l'environnement.
///
/// # Errors
///
/// `AGT-BUCKET-003` si une variable de bornes n'est pas un nombre strictement positif,
/// ou si `BUCKET_PART_SIZE` (Mio) est hors de 5..=10 Mio.
pub fn limits_from_env() -> Result<Limits> {
    let read_concurrency = env_usize("BUCKET_READ_CONCURRENCY", DEFAULT_CONCURRENCY, "AGT-BUCKET-003")?;
    let write_concurrency = env_usize("BUCKET_WRITE_CONCURRENCY", DEFAULT_CONCURRENCY, "AGT-BUCKET-003")?;
    if read_concurrency == 0 || write_concurrency == 0 {
        return Err(Error::Other(
            "AGT-BUCKET-003 read/write concurrency must be strictly positive".to_string(),
        ));
    }
    let part_mib = env_usize(
        "BUCKET_PART_SIZE",
        MAX_PART_SIZE / (1024 * 1024),
        "AGT-BUCKET-003",
    )?;
    let part_size = part_mib.saturating_mul(1024 * 1024);
    if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&part_size) {
        return Err(Error::Other(format!(
            "AGT-BUCKET-003 BUCKET_PART_SIZE must be within 5..=10 MiB, got {part_mib} MiB"
        )));
    }
    Ok(Limits {
        read_concurrency,
        write_concurrency,
        part_size,
    })
}

// ---------------------------------------------------------------------------
// Stockage source/cible : trait interne, implémentation aws-sdk-s3
// ---------------------------------------------------------------------------

/// Erreur du stockage source/cible.
#[derive(Debug)]
pub enum StoreError {
    /// L'objet n'existe pas (suppression légitime entre listing et lecture).
    NotFound,
    /// Autre échec.
    Other(Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("object not found"),
            Self::Other(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound => None,
            Self::Other(err) => Some(err),
        }
    }
}

impl From<Error> for StoreError {
    fn from(err: Error) -> Self {
        Self::Other(err)
    }
}

/// Métadonnées d'un objet : celles que le HEAD rend, celles que l'écriture grave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectAttributes {
    /// En-tête Content-Type.
    pub content_type: Option<String>,
    /// En-tête Content-Disposition.
    pub content_disposition: Option<String>,
    /// En-tête Content-Encoding.
    pub content_encoding: Option<String>,
    /// En-tête Cache-Control.
    pub cache_control: Option<String>,
    /// Métadonnées utilisateur (`x-amz-meta-*`, nom sans préfixe), triées.
    pub user_metadata: BTreeMap<String, String>,
}

/// Ce que le HEAD d'un objet rend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadMeta {
    /// Taille annoncée en octets.
    pub size: u64,
    /// `ETag` S3.
    pub etag: Option<String>,
    /// Métadonnées de l'objet.
    pub attributes: ObjectAttributes,
}

/// Objet tel que listé par le bucket.
#[derive(Debug, Clone)]
pub struct ListedObject {
    /// Clé exacte de l'objet, telle que rendue par le listing.
    pub key: String,
    /// Taille annoncée.
    pub size: u64,
    /// Date de dernière modification.
    pub mtime: Option<jiff::Timestamp>,
}

/// Objet ouvert en flux : taille annoncée et octets.
pub struct OpenObject {
    /// Taille annoncée par la réponse.
    pub size: u64,
    /// Octets de l'objet, en flux.
    pub stream: futures_util::stream::BoxStream<'static, Result<Bytes>>,
}

impl std::fmt::Debug for OpenObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenObject")
            .field("size", &self.size)
            .field("stream", &"<stream>")
            .finish()
    }
}

/// Stockage source (sauvegarde) ou cible (restauration) d'objets.
///
/// Les clés transitent telles quelles, au listing comme à la lecture et à
/// l'écriture : aucune normalisation (`dossier/`, `a//b`, `x/../y`).
#[async_trait]
pub trait BucketStore: Send + Sync {
    /// Listing complet du bucket ; l'implémentation page au besoin.
    async fn list_all(&self) -> Result<Vec<ListedObject>>;

    /// HEAD : existence et métadonnées. `StoreError::NotFound` si l'objet
    /// n'existe pas.
    async fn head(&self, key: &str) -> Result<HeadMeta, StoreError>;

    /// GET en flux : taille annoncée et octets de l'objet.
    async fn get(&self, key: &str) -> Result<OpenObject, StoreError>;

    /// Écriture simple de l'objet entier.
    async fn put(&self, key: &str, payload: Bytes, attributes: &ObjectAttributes) -> Result<(), StoreError>;

    /// Ouvre un upload multipart, avec les métadonnées de l'objet ; rend
    /// l'identifiant d'upload.
    async fn create_multipart(&self, key: &str, attributes: &ObjectAttributes) -> Result<String, StoreError>;

    /// Envoie la part numérotée `number` ; rend son `ETag`.
    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: i32,
        payload: Bytes,
    ) -> Result<String, StoreError>;

    /// Termine l'upload avec le `(numéro, ETag)` de chaque part.
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(i32, String)],
    ) -> Result<(), StoreError>;

    /// Abandonne l'upload en cours : aucune part envoyée n'est conservée.
    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError>;
}

/// Traduit une erreur du SDK : 404/`NoSuchKey` devient `NotFound` (suppression
/// légitime, jamais rejouée), le reste est un échec.
fn sdk_error(operation: &str, key: &str, err: impl Into<aws_sdk_s3::Error>) -> StoreError {
    let err = err.into();
    if matches!(err.code(), Some("NoSuchKey" | "NotFound" | "404")) {
        return StoreError::NotFound;
    }
    // la chaîne complète : `Display` seul ne dit que « unhandled error »
    let detail = aws_sdk_s3::error::DisplayErrorContext(&err);
    StoreError::Other(Error::Other(format!("{operation} of `{key}` failed: {detail}")))
}

/// Taille annoncée (`Content-Length`) convertie sans débordement.
fn announced_size(operation: &str, key: &str, length: Option<i64>) -> Result<u64, StoreError> {
    length.and_then(|value| u64::try_from(value).ok()).ok_or_else(|| {
        StoreError::Other(Error::Other(format!(
            "{operation} of `{key}` failed: missing or negative content length"
        )))
    })
}

/// Métadonnées utilisateur d'une réponse S3, triées, nom sans préfixe.
fn user_metadata_from(metadata: Option<&HashMap<String, String>>) -> BTreeMap<String, String> {
    metadata
        .map(|metadata| {
            metadata
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Stockage S3 réel : SDK officiel `aws-sdk-s3`, path-style, clés brutes.
struct S3Store {
    client: Client,
    bucket: String,
}

#[async_trait]
impl BucketStore for S3Store {
    async fn list_all(&self) -> Result<Vec<ListedObject>> {
        let mut objects = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut request = self.client.list_objects_v2().bucket(&self.bucket);
            if let Some(token) = token.as_deref() {
                request = request.continuation_token(token);
            }
            let page = request
                .send()
                .await
                .map_err(|err| Error::Other(format!("AGT-BUCKET-010 listing the bucket failed: {err}")))?;
            for object in page.contents() {
                let Some(key) = object.key() else {
                    return Err(Error::Other(
                        "AGT-BUCKET-010 listing the bucket failed: object without key".to_string(),
                    ));
                };
                let size = object
                    .size()
                    .and_then(|value| u64::try_from(value).ok())
                    .ok_or_else(|| {
                        Error::Other(format!(
                            "AGT-BUCKET-010 listing the bucket failed: object `{key}` without size"
                        ))
                    })?;
                let mtime = object
                    .last_modified()
                    .and_then(|date| jiff::Timestamp::from_second(date.secs()).ok());
                objects.push(ListedObject {
                    key: key.to_string(),
                    size,
                    mtime,
                });
            }
            let truncated = page.is_truncated().unwrap_or(false);
            token = page.next_continuation_token().map(String::from);
            if !truncated || token.is_none() {
                break;
            }
        }
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(objects)
    }

    async fn head(&self, key: &str) -> Result<HeadMeta, StoreError> {
        let output = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|err| sdk_error("reading attributes", key, err))?;
        Ok(HeadMeta {
            size: announced_size("reading attributes", key, output.content_length())?,
            etag: output.e_tag().map(String::from),
            attributes: ObjectAttributes {
                content_type: output.content_type().map(String::from),
                content_disposition: output.content_disposition().map(String::from),
                content_encoding: output.content_encoding().map(String::from),
                cache_control: output.cache_control().map(String::from),
                user_metadata: user_metadata_from(output.metadata()),
            },
        })
    }

    async fn get(&self, key: &str) -> Result<OpenObject, StoreError> {
        let output = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|err| sdk_error("reading", key, err))?;
        let size = announced_size("reading", key, output.content_length())?;
        let key = key.to_string();
        let stream =
            futures_util::stream::unfold((output.body, false, key), |(mut body, done, key)| async move {
                if done {
                    return None;
                }
                match body.next().await {
                    Some(Ok(bytes)) => Some((Ok(bytes), (body, false, key))),
                    Some(Err(err)) => Some((
                        Err(Error::Other(format!("reading `{key}` stream failed: {err}"))),
                        (body, true, key),
                    )),
                    None => None,
                }
            })
            .boxed();
        Ok(OpenObject { size, stream })
    }

    async fn put(&self, key: &str, payload: Bytes, attributes: &ObjectAttributes) -> Result<(), StoreError> {
        let mut request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(payload));
        if let Some(value) = &attributes.content_type {
            request = request.content_type(value.clone());
        }
        if let Some(value) = &attributes.content_disposition {
            request = request.content_disposition(value.clone());
        }
        if let Some(value) = &attributes.content_encoding {
            request = request.content_encoding(value.clone());
        }
        if let Some(value) = &attributes.cache_control {
            request = request.cache_control(value.clone());
        }
        if !attributes.user_metadata.is_empty() {
            request = request.set_metadata(Some(
                attributes
                    .user_metadata
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            ));
        }
        request
            .send()
            .await
            .map_err(|err| sdk_error("writing", key, err))?;
        Ok(())
    }

    async fn create_multipart(&self, key: &str, attributes: &ObjectAttributes) -> Result<String, StoreError> {
        let mut create = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key);
        if let Some(value) = &attributes.content_type {
            create = create.content_type(value.clone());
        }
        if let Some(value) = &attributes.content_disposition {
            create = create.content_disposition(value.clone());
        }
        if let Some(value) = &attributes.content_encoding {
            create = create.content_encoding(value.clone());
        }
        if let Some(value) = &attributes.cache_control {
            create = create.cache_control(value.clone());
        }
        if !attributes.user_metadata.is_empty() {
            create = create.set_metadata(Some(
                attributes
                    .user_metadata
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            ));
        }
        let created = create
            .send()
            .await
            .map_err(|err| sdk_error("multipart creation", key, err))?;
        created.upload_id().map(String::from).ok_or_else(|| {
            StoreError::Other(Error::Other(format!(
                "multipart creation of `{key}` returned no upload identifier"
            )))
        })
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: i32,
        payload: Bytes,
    ) -> Result<String, StoreError> {
        let length = i64::try_from(payload.len()).map_err(|_| {
            StoreError::Other(Error::Other(format!("multipart part of `{key}` overflows i64")))
        })?;
        let uploaded = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(number)
            .content_length(length)
            .body(ByteStream::from(payload))
            .send()
            .await
            .map_err(|err| sdk_error("multipart part", key, err))?;
        Ok(uploaded.e_tag().map(String::from).unwrap_or_default())
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(i32, String)],
    ) -> Result<(), StoreError> {
        let parts = parts
            .iter()
            .map(|(number, etag)| {
                CompletedPart::builder()
                    .part_number(*number)
                    .e_tag(etag.clone())
                    .build()
            })
            .collect::<Vec<_>>();
        let completion = CompletedMultipartUpload::builder().set_parts(Some(parts)).build();
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(completion)
            .send()
            .await
            .map_err(|err| sdk_error("multipart completion", key, err))?;
        Ok(())
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
            .map_err(|err| sdk_error("multipart abort", key, err))?;
        Ok(())
    }
}

/// Construit le stockage S3 du bucket.
///
/// Path-style, identifiants et endpoint depuis l'environnement, sommes de
/// contrôle seulement si l'opération l'exige, aucun délai global (seuls la
/// connexion et un flux arrêté sont bornés), retries standards.
///
/// # Errors
///
/// `AGT-BUCKET-004` si le client ne peut pas être construit.
// Le SDK ne peut pas échouer à la construction à ce jour, mais le contrat
// (`AGT-BUCKET-004`) garde la porte ouverte à une construction validée.
#[allow(clippy::unnecessary_wraps)]
pub fn build_store(settings: &Settings) -> Result<Arc<dyn BucketStore>> {
    let credentials = Credentials::new(
        settings.access_key_id.clone(),
        settings.secret_access_key.clone(),
        None,
        None,
        "vynil-agent-bucket",
    );
    // Client HTTP fourni à la main : rustls avec l'anneau `ring`, la même pile
    // TLS que le reste du workspace (le client par défaut du SDK tirerait
    // aws-lc-rs).
    let http_client = S3HttpClientBuilder::new()
        .tls_provider(TlsProvider::Rustls(tls::rustls_provider::CryptoMode::Ring))
        .build_https();
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(settings.region.clone()))
        .credentials_provider(credentials)
        .endpoint_url(settings.endpoint.clone())
        .force_path_style(true)
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
        .retry_config(RetryConfig::standard())
        .timeout_config(TimeoutConfig::builder().connect_timeout(CONNECT_TIMEOUT).build())
        .stalled_stream_protection(
            StalledStreamProtectionConfig::enabled()
                .grace_period(STALLED_STREAM_GRACE)
                .build(),
        )
        .http_client(http_client)
        .build();
    Ok(Arc::new(S3Store {
        client: Client::from_conf(config),
        bucket: settings.bucket.clone(),
    }))
}

// ---------------------------------------------------------------------------
// Manifeste
// ---------------------------------------------------------------------------

/// Nom du manifeste dans l'arbre du snapshot.
const MANIFEST_NAME: &str = "manifest.json";
/// Préfixe des chemins dérivés des clés.
const OBJECTS_PREFIX: &str = "objects";

/// Une entrée du manifeste : tout ce que la restauration doit réécrire.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq, Ord, PartialOrd)]
pub struct ManifestEntry {
    /// Chemin de l'objet dans l'arbre du snapshot, relatif à la racine.
    pub path: String,
    /// Taille annoncée en octets.
    pub size: u64,
    /// `ETag` S3 au moment de la sauvegarde.
    pub etag: Option<String>,
    /// En-tête Content-Type.
    pub content_type: Option<String>,
    /// En-tête Content-Disposition.
    pub content_disposition: Option<String>,
    /// En-tête Content-Encoding.
    pub content_encoding: Option<String>,
    /// En-tête Cache-Control.
    pub cache_control: Option<String>,
    /// Métadonnées utilisateur (`x-amz-meta-*`), triées.
    pub user_metadata: BTreeMap<String, String>,
}

/// Le manifeste clé → entrée, contenu du fichier `manifest.json` du snapshot.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq, Ord, PartialOrd)]
pub struct Manifest {
    /// Entrées triées par clé.
    pub entries: BTreeMap<String, ManifestEntry>,
}

/// Chemin de l'objet dans l'arbre du snapshot, dérivé de l'empreinte SHA-256 de la clé.
fn object_path(key: &str) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(digest.len().saturating_mul(2));
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    let (shard, _) = hex.split_at(2);
    format!("{OBJECTS_PREFIX}/{shard}/{hex}")
}

/// Métadonnées à écrire avec l'objet, d'après son entrée de manifeste.
fn attributes_from(entry: &ManifestEntry) -> ObjectAttributes {
    ObjectAttributes {
        content_type: entry.content_type.clone(),
        content_disposition: entry.content_disposition.clone(),
        content_encoding: entry.content_encoding.clone(),
        cache_control: entry.cache_control.clone(),
        user_metadata: entry.user_metadata.clone(),
    }
}

/// Entrée de manifeste d'un objet, d'après ce que son HEAD rend.
fn manifest_entry_from(key: &str, meta: &HeadMeta) -> ManifestEntry {
    ManifestEntry {
        path: format!("/{}", object_path(key)),
        size: meta.size,
        etag: meta.etag.clone(),
        content_type: meta.attributes.content_type.clone(),
        content_disposition: meta.attributes.content_disposition.clone(),
        content_encoding: meta.attributes.content_encoding.clone(),
        cache_control: meta.attributes.cache_control.clone(),
        user_metadata: meta.attributes.user_metadata.clone(),
    }
}

// ---------------------------------------------------------------------------
// Ponts BucketStore (async) <-> rustic_core (sync)
// ---------------------------------------------------------------------------

/// Lecteur synchronique sur le flux d'un objet : compte les octets lus et échoue si
/// le flux s'arrête avant la taille annoncée (objet tronqué).
struct SizeCheckedReader {
    handle: tokio::runtime::Handle,
    stream: futures_util::stream::BoxStream<'static, Result<Bytes>>,
    /// Octets encore non délivrés.
    buffer: Bytes,
    /// Taille annoncée par le listing.
    expected: u64,
    /// Octets déjà délivrés.
    read: u64,
    /// Le flux sous-jacent est épuisé.
    exhausted: bool,
    /// Permit de lecture : la limite de concurrence tient tant que l'objet est lu.
    _permit: OwnedSemaphorePermit,
}

impl Read for SizeCheckedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let take = buf.len().min(self.buffer.len());
            if take > 0 {
                let destination = buf
                    .get_mut(..take)
                    .ok_or_else(|| std::io::Error::other("short destination buffer"))?;
                // `Bytes::slice` partage le mémoire sous-jacent : la queue reste
                // en place, sans recopie.
                let head = self.buffer.slice(..take);
                destination.copy_from_slice(&head);
                self.buffer = self.buffer.slice(take..);
                let count =
                    u64::try_from(take).map_err(|_| std::io::Error::other("read count overflows u64"))?;
                self.read = self.read.saturating_add(count);
                return Ok(take);
            }
            if self.exhausted {
                if self.read != self.expected {
                    return Err(std::io::Error::other(format!(
                        "truncated object: {} of {} bytes read",
                        self.read, self.expected
                    )));
                }
                return Ok(0);
            }
            match self.handle.block_on(self.stream.next()) {
                Some(Ok(bytes)) => {
                    if !bytes.is_empty() {
                        self.buffer = bytes;
                    }
                }
                Some(Err(err)) => return Err(std::io::Error::other(err)),
                None => self.exhausted = true,
            }
        }
    }
}

/// Origine du contenu d'une entrée de snapshot.
#[derive(Clone)]
enum OpenSource {
    /// Objet à relire dans le stockage.
    Store {
        store: Arc<dyn BucketStore>,
        key: String,
    },
    /// Contenu déjà en mémoire (le manifeste).
    Memory(Bytes),
}

/// Comment ouvrir un objet du bucket pour `rustic_core` : GET en flux, avec la limite
/// de concurrence et le contrôle de taille.
#[derive(Clone)]
struct ObjectOpen {
    handle: tokio::runtime::Handle,
    source: OpenSource,
    expected_size: u64,
    gate: Arc<Semaphore>,
    /// Clés dont le GET a rendu `NotFound` : supprimées entre le HEAD et la
    /// lecture. L'appelant les retire du snapshot et réarchive.
    vanished: Arc<Mutex<HashSet<String>>>,
}

impl ReadSourceOpen for ObjectOpen {
    type Reader = SizeCheckedReader;

    fn open(self) -> RusticResult<Self::Reader> {
        let Self {
            handle,
            source,
            expected_size,
            gate,
            vanished,
        } = self;
        let permit = handle.block_on(gate.acquire_owned()).map_err(|err| {
            RusticError::new(
                ErrorKind::Internal,
                format!("read concurrency gate broken: {err}"),
            )
        })?;
        let stream = match source {
            OpenSource::Memory(bytes) => futures_util::stream::iter([Ok::<Bytes, Error>(bytes)]).boxed(),
            OpenSource::Store { store, key } => {
                let opened = handle.block_on(retry_store("get", {
                    let store = store.clone();
                    let key = key.clone();
                    move || {
                        let store = store.clone();
                        let key = key.clone();
                        async move { store.get(&key).await }
                    }
                }));
                match opened {
                    Ok(opened) => {
                        if opened.size != expected_size {
                            return Err(RusticError::new(
                                ErrorKind::InputOutput,
                                format!(
                                    "object `{key}` changed during backup: announced {expected_size} bytes, \
                                     store reports {}",
                                    opened.size
                                ),
                            ));
                        }
                        opened.stream
                    }
                    Err(StoreError::NotFound) => {
                        // supprimé entre le HEAD et la lecture : noté pour que
                        // l'appelant l'écarte du snapshot et réarchive
                        lock(&vanished).insert(key.clone());
                        return Err(RusticError::new(
                            ErrorKind::InputOutput,
                            format!("object `{key}` disappeared during the backup"),
                        ));
                    }
                    Err(err) => {
                        return Err(RusticError::new(
                            ErrorKind::InputOutput,
                            format!("reading object `{key}` failed: {err}"),
                        ));
                    }
                }
            }
        };
        Ok(SizeCheckedReader {
            handle,
            stream,
            buffer: Bytes::new(),
            expected: expected_size,
            read: 0,
            exhausted: false,
            _permit: permit,
        })
    }
}

/// Source de sauvegarde : les entrées sont préparées d'avance (manifeste inclus).
struct ObjectSource {
    entries: Vec<ReadSourceEntry<ObjectOpen>>,
}

impl ReadSource for ObjectSource {
    type Iter = std::vec::IntoIter<RusticResult<ReadSourceEntry<ObjectOpen>>>;
    type Open = ObjectOpen;

    fn size(&self) -> RusticResult<Option<u64>> {
        Ok(Some(
            self.entries
                .iter()
                .filter(|entry| entry.node.is_file())
                .map(|entry| entry.node.meta.size)
                .sum(),
        ))
    }

    fn entries(&self) -> Self::Iter {
        self.entries
            .clone()
            .into_iter()
            .map(Ok)
            .collect::<Vec<_>>()
            .into_iter()
    }
}

// ---------------------------------------------------------------------------
// Dépôt rustic
// ---------------------------------------------------------------------------

fn open_repository(repo_str: &str, password: &str) -> RusticResult<Repository<rustic_core::OpenStatus>> {
    let mut backend_options = BackendOptions::default();
    backend_options.repository = Some(repo_str.to_string());
    let backends = backend_options.to_backends()?;
    let credentials = RusticCredentials::password(password);
    let mut repo_options = RepositoryOptions::default();
    // Aucun contenu d'objet sur disque : le cache de blobs est désactivé.
    repo_options.no_cache = true;
    let repo = Repository::new_with_progress(&repo_options, &backends, NoProgressBars)?;
    if repo.config_id()?.is_none() {
        repo.init(&credentials, &KeyOptions::default(), &ConfigOptions::default())
    } else {
        repo.open(&credentials)
    }
}

fn open_repository_indexed(
    repo_str: &str,
    password: &str,
) -> RusticResult<Repository<rustic_core::IndexedFullStatus>> {
    open_repository(repo_str, password)?.to_indexed()
}

/// Ouvre un dépôt **existant** sans jamais le créer : une erreur si le dépôt
/// est absent (`config_id` vide).
fn open_repository_existing(
    repo_str: &str,
    password: &str,
) -> RusticResult<Repository<rustic_core::OpenStatus>> {
    let mut backend_options = BackendOptions::default();
    backend_options.repository = Some(repo_str.to_string());
    let backends = backend_options.to_backends()?;
    let credentials = RusticCredentials::password(password);
    let mut repo_options = RepositoryOptions::default();
    repo_options.no_cache = true;
    let repo = Repository::new_with_progress(&repo_options, &backends, NoProgressBars)?;
    if repo.config_id()?.is_none() {
        return Err(RusticError::new(
            ErrorKind::InputOutput,
            format!("repository `{repo_str}` does not exist"),
        ));
    }
    repo.open(&credentials)
}

fn open_repository_existing_indexed(
    repo_str: &str,
    password: &str,
) -> RusticResult<Repository<rustic_core::IndexedFullStatus>> {
    open_repository_existing(repo_str, password)?.to_indexed()
}

fn rustic_to_error(id: &str, context: &str, err: &RusticError) -> Error {
    Error::Other(format!("{id} {context}: {}", err.display_log()))
}

/// Charge le manifeste d'un snapshot, `None` si le fichier `manifest.json` est absent.
fn load_manifest(
    repo: &Repository<rustic_core::IndexedFullStatus>,
    tree: TreeId,
) -> RusticResult<Option<Manifest>> {
    let tree = repo.get_tree(&tree)?;
    for node in tree.nodes {
        if node.is_file() && node.name() == std::ffi::OsStr::new(MANIFEST_NAME) {
            let mut buffer = Vec::new();
            repo.dump(&node, &mut buffer)?;
            return serde_json::from_slice(&buffer).map(Some).map_err(|err| {
                RusticError::new(
                    ErrorKind::InvalidInput,
                    format!("manifest `{MANIFEST_NAME}` is not valid JSON: {err}"),
                )
            });
        }
    }
    Ok(None)
}

/// Index des nœuds fichiers d'un arbre : chemin (relatif, `/…`) → (taille, mtime).
fn index_tree_nodes(
    repo: &Repository<rustic_core::IndexedFullStatus>,
    tree: TreeId,
    prefix: &str,
    index: &mut HashMap<PathBuf, (u64, Option<jiff::Timestamp>)>,
) -> RusticResult<()> {
    let tree = repo.get_tree(&tree)?;
    for node in tree.nodes {
        let name = node.name().to_string_lossy().into_owned();
        let path = PathBuf::from(prefix).join(&name);
        if node.is_dir() {
            if let Some(subtree) = node.subtree {
                index_tree_nodes(repo, subtree, &path.to_string_lossy(), index)?;
            }
        } else if node.is_file() {
            index.insert(path, (node.meta.size, node.meta.mtime));
        }
    }
    Ok(())
}

/// Index des nœuds fichiers d'un arbre : chemin (relatif, `/…`) → nœud, pour que
/// la restauration ne relise pas l'arbre à chaque objet.
fn index_tree_files(
    repo: &Repository<rustic_core::IndexedFullStatus>,
    tree: TreeId,
    prefix: &str,
    index: &mut HashMap<PathBuf, Node>,
) -> RusticResult<()> {
    let tree = repo.get_tree(&tree)?;
    for node in tree.nodes {
        let name = node.name().to_string_lossy().into_owned();
        let path = PathBuf::from(prefix).join(&name);
        if node.is_dir() {
            if let Some(subtree) = node.subtree {
                index_tree_files(repo, subtree, &path.to_string_lossy(), index)?;
            }
        } else if node.is_file() {
            index.insert(path, node);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reprise des erreurs transitoires
// ---------------------------------------------------------------------------

const RETRY_ATTEMPTS: usize = 3;
const RETRY_BACKOFFS: [std::time::Duration; 2] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
];
/// Nombre maximal de reprises d'une archive quand des objets disparaissent entre
/// le HEAD et le GET (bogue « objet supprimé pendant la sauvegarde »).
const MAX_VANISHED_RETRIES: usize = 3;

/// Trois essais avec attente croissante ; `NotFound` (suppression légitime) n'est jamais
/// rejoué.
async fn retry_store<T, F, Fut>(operation: &str, mut f: F) -> Result<T, StoreError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StoreError>>,
{
    let mut attempt = 0usize;
    loop {
        match f().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                let transient = !matches!(err, StoreError::NotFound);
                let next_attempt = attempt.saturating_add(1);
                if !transient || next_attempt >= RETRY_ATTEMPTS {
                    return Err(err);
                }
                tracing::warn!(
                    "{operation}: transient error ({err}), retry {}/{}",
                    next_attempt,
                    RETRY_ATTEMPTS
                );
                if let Some(backoff) = RETRY_BACKOFFS.get(attempt) {
                    tokio::time::sleep(*backoff).await;
                }
                attempt = next_attempt;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Sauvegarde
// ---------------------------------------------------------------------------

/// Ce que `bucket backup` doit faire.
#[derive(Debug, Clone)]
pub struct BackupRequest {
    /// Nom logique du hôte/bucket : regroupe les snapshots entre eux.
    pub host: String,
    /// Tags à graver sur le snapshot.
    pub tags: Vec<String>,
    /// Bornes de débit.
    pub limits: Limits,
}

/// Bilan d'une sauvegarde.
#[derive(Debug, Clone)]
pub struct BackupReport {
    /// Objets du bucket au moment du listing, hors disparus.
    pub objects: usize,
    /// Somme de leurs tailles.
    pub bytes: u64,
    /// Objets effectivement relus (n'entrant pas dans le snapshot parent).
    pub re_read: usize,
    /// Objets disparus entre le listing et la lecture.
    pub disappeared: usize,
    /// Identifiant du snapshot écrit.
    pub snapshot: String,
}

/// Copie le bucket dans le dépôt rustic et écrit un snapshot complet.
///
/// # Errors
///
/// `AGT-BUCKET-010` listing impossible ; `AGT-BUCKET-011` dépôt inaccessibles ;
/// `AGT-BUCKET-012` HEAD/attributs en échec ; `AGT-BUCKET-013` écriture du snapshot
/// en échec ; `AGT-BUCKET-014` un ou plusieurs objets illisibles ou tronqués (les
/// snapshots partiels sont supprimés avant de remonter l'erreur). Un objet disparu
/// entre le HEAD et le GET est écarté du snapshot : l'archive est refaite avec le
/// snapshot partiel comme parent, au plus 3 reprises.
#[allow(clippy::too_many_lines)]
pub fn backup(
    store: &Arc<dyn BucketStore>,
    repository: &str,
    password: &str,
    request: &BackupRequest,
) -> Result<BackupReport> {
    // 1. listing complet
    let handle = tokio::runtime::Handle::current();
    let listed = handle.block_on(store.list_all())?;

    // 2. dépôt (créé s'il n'existe pas), index complet
    let repo = open_repository_indexed(repository, password)
        .map_err(|err| rustic_to_error("AGT-BUCKET-011", "opening the repository failed", &err))?;

    // 3. snapshot parent du même host, et son manifeste/index
    let snapshots = repo
        .get_all_snapshots()
        .map_err(|err| rustic_to_error("AGT-BUCKET-011", "listing snapshots failed", &err))?;
    let parent = snapshots
        .iter()
        .filter(|snap| snap.hostname == request.host)
        .max_by(|a, b| a.time.cmp(&b.time).then_with(|| a.id.cmp(&b.id)));
    let (parent_manifest, parent_nodes) = match parent {
        Some(snap) => {
            // un parent sans manifeste reste toléré à la sauvegarde
            let manifest = load_manifest(&repo, snap.tree)
                .map_err(|err| rustic_to_error("AGT-BUCKET-011", "reading parent manifest failed", &err))?
                .unwrap_or_default();
            let mut nodes = HashMap::new();
            index_tree_nodes(&repo, snap.tree, "/", &mut nodes)
                .map_err(|err| rustic_to_error("AGT-BUCKET-011", "reading parent tree failed", &err))?;
            (manifest, nodes)
        }
        None => (Manifest::default(), HashMap::new()),
    };

    // 4. classement : inchangés (manifeste parent repris) vs à relire
    let mut plan = Vec::with_capacity(listed.len());
    for object in &listed {
        let unchanged = parent_nodes
            .get(&PathBuf::from(format!("/{}", object_path(&object.key))))
            .is_some_and(|(size, mtime)| *size == object.size && *mtime == object.mtime)
            .then(|| parent_manifest.entries.get(&object.key).cloned())
            .flatten();
        plan.push((object.clone(), unchanged));
    }

    // 5. les à relire : HEAD (existence + attributs), limitation de concurrence
    let gate = Arc::new(Semaphore::new(request.limits.read_concurrency));
    let mut manifest = Manifest::default();
    let mut entries: Vec<ReadSourceEntry<ObjectOpen>> = Vec::new();
    let mut disappeared = 0usize;
    let mut re_read = 0usize;
    let mut bytes = 0u64;
    // Clés dont le GET rendra `NotFound` : écartées du snapshot, qui est réarchivé
    let vanished: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    let heads = plan
        .iter()
        .filter(|(_, unchanged)| unchanged.is_none())
        .map(|(object, _)| {
            let store = store.clone();
            let gate = gate.clone();
            let object = object.clone();
            async move {
                let result = match gate.acquire().await {
                    Ok(_permit) => {
                        let key = object.key.clone();
                        let store = store.clone();
                        retry_store("head", move || {
                            let store = store.clone();
                            let key = key.clone();
                            async move { store.head(&key).await }
                        })
                        .await
                    }
                    Err(err) => Err(StoreError::Other(Error::Other(err.to_string()))),
                };
                (object, result)
            }
        })
        .collect::<FuturesOrdered<_>>();

    for (object, result) in handle.block_on(heads.collect::<Vec<_>>()) {
        match result {
            Ok(meta) => {
                let entry = manifest_entry_from(&object.key, &meta);
                re_read = re_read.saturating_add(1);
                bytes = bytes.saturating_add(entry.size);
                entries.push(read_source_entry(store, &object, &gate, &entry, &vanished));
                manifest.entries.insert(object.key.clone(), entry);
            }
            Err(StoreError::NotFound) => {
                disappeared = disappeared.saturating_add(1);
                tracing::warn!(
                    "object `{}` disappeared between listing and read; skipped",
                    object.key
                );
            }
            Err(err) => {
                return Err(Error::Other(format!(
                    "AGT-BUCKET-012 reading attributes of `{}` failed: {err}",
                    object.key
                )));
            }
        }
    }

    // 6. les inchangés : entrée du manifeste parent reprise, rustic ne les relira pas
    for (object, unchanged) in &plan {
        if let Some(entry) = unchanged {
            bytes = bytes.saturating_add(entry.size);
            manifest.entries.insert(object.key.clone(), entry.clone());
            entries.push(read_source_entry(store, object, &gate, entry, &vanished));
        }
    }

    // 7. le manifeste lui-même, en mémoire
    let manifest_bytes = serde_json::to_vec(&manifest)
        .map_err(|err| Error::Other(format!("AGT-BUCKET-013 serializing the manifest failed: {err}")))?;
    entries.push(manifest_entry(&gate, &manifest_bytes, &vanished));
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    // 8. archive : rustic lit les objets via ObjectOpen, ne touchant pas aux inchangés.
    //    Un objet disparu entre le HEAD et le GET (NotFound au get) est toléré :
    //    écarté du manifeste, l'archive est refaite avec le snapshot partiel comme
    //    parent (au plus MAX_VANISHED_RETRIES fois) ; les snapshots partiels sont
    //    supprimés ensuite. Toute autre erreur : le snapshot est supprimé, échec.
    let mut backup_opts = BackupOptions::default();
    let mut criterion = SnapshotGroupCriterion::new();
    criterion.hostname = true;
    backup_opts.parent_opts.group_by = Some(criterion);
    if let Some(snap) = parent {
        backup_opts.parent_opts.parents = vec![snap.id.to_string()];
    }
    let tags = request
        .tags
        .iter()
        .map(|tag| {
            tag.parse::<StringList>()
                .map_err(|err| Error::Other(format!("AGT-BUCKET-010 tag `{tag}` is not a valid tag: {err}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut snapshot_options = SnapshotOptions::default();
    snapshot_options.host = Some(request.host.clone());
    snapshot_options.tags = tags;
    let mut attempt = 0usize;
    // snapshots partiels remplacés par la reprise, à supprimer en cas de succès
    let mut partials = Vec::new();
    let saved = loop {
        let snapshot = snapshot_options
            .clone()
            .to_snapshot()
            .map_err(|err| rustic_to_error("AGT-BUCKET-010", "building the snapshot failed", &err))?;
        let source = ObjectSource {
            entries: std::mem::take(&mut entries),
        };
        let saved = match repo.archive(&backup_opts, &source, snapshot, &[PathBuf::from("/")]) {
            Ok(saved) => saved,
            Err(err) => {
                // une reprise qui échoue ne doit pas laisser un snapshot partiel restaurable
                if !partials.is_empty()
                    && let Err(cleanup) = repo.delete_snapshots(&partials)
                {
                    tracing::warn!("removing the partial snapshots failed: {}", cleanup.display_log());
                }
                return Err(rustic_to_error(
                    "AGT-BUCKET-013",
                    "archiving the bucket failed",
                    &err,
                ));
            }
        };
        let error_count = saved.summary.as_ref().map_or(0, |summary| summary.error_count);
        if error_count == 0 {
            break saved;
        }
        let lost: Vec<String> = lock(&vanished).drain().collect();
        let lost_count = u64::try_from(lost.len()).unwrap_or(u64::MAX);
        if lost.is_empty() || lost_count != error_count {
            // toute autre erreur : supprimer les snapshots partiels, échouer
            let mut doomed = vec![saved.id];
            doomed.extend(partials);
            repo.delete_snapshots(&doomed).map_err(|err| {
                rustic_to_error("AGT-BUCKET-014", "removing the partial snapshot failed", &err)
            })?;
            return Err(Error::Other(format!(
                "AGT-BUCKET-014 {error_count} object(s) could not be read; \
                 the partial snapshot was removed"
            )));
        }
        if attempt >= MAX_VANISHED_RETRIES {
            let mut doomed = vec![saved.id];
            doomed.extend(partials);
            repo.delete_snapshots(&doomed).map_err(|err| {
                rustic_to_error("AGT-BUCKET-014", "removing the partial snapshot failed", &err)
            })?;
            return Err(Error::Other(format!(
                "AGT-BUCKET-014 {error_count} object(s) disappeared during the backup; \
                 retry limit reached, the partial snapshots were removed"
            )));
        }
        attempt = attempt.saturating_add(1);
        // écartés du manifeste et des compteurs, avec un warning chacun
        for key in &lost {
            if let Some(entry) = manifest.entries.remove(key) {
                disappeared = disappeared.saturating_add(1);
                re_read = re_read.saturating_sub(1);
                bytes = bytes.saturating_sub(entry.size);
                tracing::warn!(
                    "object `{key}` disappeared between listing and read; excluded from the snapshot"
                );
            }
        }
        // mêmes sources, manifeste à jour : les objets sains ne sont pas relus
        // (le snapshot partiel, désormais parent, les couvre déjà)
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|err| Error::Other(format!("AGT-BUCKET-013 serializing the manifest failed: {err}")))?;
        entries = plan
            .iter()
            .filter_map(|(object, _)| {
                manifest
                    .entries
                    .get(&object.key)
                    .map(|entry| read_source_entry(store, object, &gate, entry, &vanished))
            })
            .collect();
        entries.push(manifest_entry(&gate, &manifest_bytes, &vanished));
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let partial_id = saved.id.to_string();
        partials.push(saved.id);
        backup_opts.parent_opts.parents = vec![partial_id];
    };
    if !partials.is_empty() {
        repo.delete_snapshots(&partials).map_err(|err| {
            rustic_to_error("AGT-BUCKET-014", "removing the partial snapshots failed", &err)
        })?;
    }

    Ok(BackupReport {
        objects: manifest.entries.len(),
        bytes,
        re_read,
        disappeared,
        snapshot: saved.id.to_string(),
    })
}

/// Entrée rustic d'un objet à relire.
fn read_source_entry(
    store: &Arc<dyn BucketStore>,
    object: &ListedObject,
    gate: &Arc<Semaphore>,
    entry: &ManifestEntry,
    vanished: &Arc<Mutex<HashSet<String>>>,
) -> ReadSourceEntry<ObjectOpen> {
    let path = PathBuf::from(format!("/{}", entry.path));
    let name = path.file_name().map_or_else(
        || std::ffi::OsString::from("object"),
        std::ffi::OsStr::to_os_string,
    );
    let node = Node::new_node(&name, NodeType::File, Metadata {
        size: entry.size,
        mtime: object.mtime,
        ..Metadata::default()
    });
    ReadSourceEntry {
        path,
        node,
        open: Some(ObjectOpen {
            handle: tokio::runtime::Handle::current(),
            source: OpenSource::Store {
                store: store.clone(),
                key: object.key.clone(),
            },
            expected_size: entry.size,
            gate: gate.clone(),
            vanished: vanished.clone(),
        }),
    }
}

/// Entrée rustic du fichier manifeste, déjà en mémoire.
fn manifest_entry(
    gate: &Arc<Semaphore>,
    bytes: &[u8],
    vanished: &Arc<Mutex<HashSet<String>>>,
) -> ReadSourceEntry<ObjectOpen> {
    let size = u64::try_from(bytes.len()).unwrap_or_default();
    ReadSourceEntry {
        path: PathBuf::from(format!("/{MANIFEST_NAME}")),
        node: Node::new_node(
            &std::ffi::OsString::from(MANIFEST_NAME),
            NodeType::File,
            Metadata {
                size,
                ..Metadata::default()
            },
        ),
        open: Some(ObjectOpen {
            handle: tokio::runtime::Handle::current(),
            source: OpenSource::Memory(Bytes::from(bytes.to_vec())),
            expected_size: size,
            gate: gate.clone(),
            vanished: vanished.clone(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Restauration
// ---------------------------------------------------------------------------

/// Écrit un objet restauré dans un upload multipart déjà ouvert : accumule au
/// plus `part_size` octets, puis envoie la part — chaque part est réessayée
/// individuellement (`retry_store`), jamais l'envoi entier. Toute erreur après
/// `create_multipart` laisse l'appelant appeler `abort_multipart`.
struct PartWriter<'a> {
    handle: &'a tokio::runtime::Handle,
    store: Arc<dyn BucketStore>,
    key: String,
    upload_id: String,
    part_size: usize,
    number: i32,
    buffer: BytesMut,
    /// Parts envoyées : (numéro, `ETag`).
    parts: Vec<(i32, String)>,
    /// Octets effectivement envoyés.
    sent: u64,
}

impl PartWriter<'_> {
    /// Envoie la part tamponnée en entier et retient son `ETag`.
    fn send_part(&mut self) -> std::io::Result<()> {
        // `split_to` sur toute la longueur : zéro recopie, le tampon repart vide.
        let part = self.buffer.split_to(self.buffer.len()).freeze();
        let part_len = u64::try_from(part.len()).unwrap_or(u64::MAX);
        self.number = self.number.saturating_add(1);
        let number = self.number;
        let store = self.store.clone();
        let key = self.key.clone();
        let upload_id = self.upload_id.clone();
        let etag = self
            .handle
            .block_on(retry_store("upload_part", move || {
                let store = store.clone();
                let key = key.clone();
                let upload_id = upload_id.clone();
                let part = part.clone();
                async move { store.upload_part(&key, &upload_id, number, part).await }
            }))
            .map_err(|err| {
                std::io::Error::other(format!("uploading part {number} of `{}` failed: {err}", self.key))
            })?;
        self.sent = self.sent.saturating_add(part_len);
        self.parts.push((number, etag));
        Ok(())
    }
}

impl std::io::Write for PartWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let space = self.part_size.saturating_sub(self.buffer.len());
        let take = buf.len().min(space);
        let head = buf
            .get(..take)
            .ok_or_else(|| std::io::Error::other("short buffer"))?;
        self.buffer.extend_from_slice(head);
        if self.buffer.len() >= self.part_size {
            self.send_part()?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            self.send_part()?;
        }
        Ok(())
    }
}

/// Ce que `bucket restore` doit faire.
#[derive(Debug, Clone)]
pub struct RestoreRequest {
    /// Restreint aux snapshots de cet hôte.
    pub host: Option<String>,
    /// Restreint aux snapshots portant tous ces tags.
    pub tags: Vec<String>,
    /// Sélection explicite du snapshot (identifiant, préfixe toléré).
    pub snapshot: Option<String>,
    /// Bornes de débit.
    pub limits: Limits,
}

/// Bilan d'une restauration.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    /// Objets réécrits.
    pub objects: usize,
    /// Somme de leurs tailles.
    pub bytes: u64,
    /// Identifiant du snapshot restauré.
    pub snapshot: String,
}

/// Contexte partagé par les threads de restauration.
struct RestoreContext<'a> {
    repo: &'a Repository<rustic_core::IndexedFullStatus>,
    store: Arc<dyn BucketStore>,
    handle: tokio::runtime::Handle,
    gate: Arc<Semaphore>,
    /// Index chemin → nœud, construit une seule fois sur l'arbre du snapshot.
    nodes: &'a HashMap<PathBuf, Node>,
    part_size: usize,
}

/// Verrou sans panique en cas d'empoisonnement : le contenu reste utilisable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Réécrit clés, contenus et métadonnées du manifeste du snapshot dans le bucket cible.
/// Ne supprime aucun objet du bucket cible.
///
/// # Errors
///
/// `AGT-BUCKET-020` dépôt absent (jamais créé) ou inaccessibles ; `AGT-BUCKET-021`
/// snapshot introuvable ou ambigu ; `AGT-BUCKET-022` lecture du dépôt en échec ou
/// `manifest.json` absent du snapshot ; `AGT-BUCKET-023` écriture refusée ou taille
/// écrite incorrecte.
#[allow(clippy::too_many_lines)]
pub fn restore(
    store: Arc<dyn BucketStore>,
    repository: &str,
    password: &str,
    request: &RestoreRequest,
) -> Result<RestoreReport> {
    let repo = open_repository_existing_indexed(repository, password)
        .map_err(|err| rustic_to_error("AGT-BUCKET-020", "opening the repository failed", &err))?;
    let snapshots = repo
        .get_all_snapshots()
        .map_err(|err| rustic_to_error("AGT-BUCKET-020", "listing snapshots failed", &err))?;
    let candidates = snapshots
        .into_iter()
        .filter(|snap| {
            request.host.as_ref().is_none_or(|host| snap.hostname == *host)
                && request.tags.iter().all(|tag| snap.tags.contains(tag))
        })
        .collect::<Vec<_>>();
    let snapshot = select_snapshot(&candidates, request.snapshot.as_deref())?;
    // la restauration exige un manifeste : un snapshot sans `manifest.json` est une erreur
    let Some(manifest) = load_manifest(&repo, snapshot.tree)
        .map_err(|err| rustic_to_error("AGT-BUCKET-022", "reading the manifest failed", &err))?
    else {
        return Err(Error::Other(format!(
            "AGT-BUCKET-022 snapshot `{}` has no `{MANIFEST_NAME}`",
            snapshot.id
        )));
    };
    let object_count = manifest.entries.len();
    let bytes: u64 = manifest.entries.values().map(|entry| entry.size).sum();

    // l'arbre du snapshot n'est lu qu'une fois : index chemin → nœud
    let mut nodes: HashMap<PathBuf, Node> = HashMap::new();
    index_tree_files(&repo, snapshot.tree, "/", &mut nodes)
        .map_err(|err| rustic_to_error("AGT-BUCKET-022", "reading the snapshot tree failed", &err))?;

    let queue: Arc<Mutex<VecDeque<(String, ManifestEntry)>>> =
        Arc::new(Mutex::new(manifest.entries.into_iter().collect()));
    let errors: Arc<Mutex<Vec<Error>>> = Arc::new(Mutex::new(Vec::new()));
    let context = RestoreContext {
        repo: &repo,
        store,
        handle: tokio::runtime::Handle::current(),
        gate: Arc::new(Semaphore::new(request.limits.write_concurrency)),
        nodes: &nodes,
        part_size: request.limits.part_size,
    };

    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(request.limits.write_concurrency.max(1));
        for _ in 0..request.limits.write_concurrency.max(1) {
            let context = &context;
            let queue = &queue;
            let errors = &errors;
            workers.push(scope.spawn(move || {
                loop {
                    let next = lock(queue).pop_front();
                    let Some((key, entry)) = next else {
                        break;
                    };
                    if let Err(err) = restore_object(context, &key, &entry) {
                        lock(errors).push(Error::Other(format!(
                            "AGT-BUCKET-023 restoring `{key}` failed: {err}"
                        )));
                    }
                }
            }));
        }
        for worker in workers {
            if let Err(err) = worker.join() {
                lock(&errors).push(Error::Other(format!(
                    "AGT-BUCKET-023 a restore worker failed: {err:?}"
                )));
            }
        }
    });

    let (error_count, first_error) = {
        let errors = lock(&errors);
        (errors.len(), errors.first().map(ToString::to_string))
    };
    if let Some(first) = first_error {
        return Err(Error::Other(format!(
            "AGT-BUCKET-023 {error_count} object(s) could not be restored; first error: {first}"
        )));
    }

    Ok(RestoreReport {
        objects: object_count,
        bytes,
        snapshot: snapshot.id.to_string(),
    })
}

fn select_snapshot(candidates: &[SnapshotFile], requested: Option<&str>) -> Result<SnapshotFile> {
    let matched = candidates
        .iter()
        .filter(|snap| requested.is_none_or(|id| snap.id.to_string().starts_with(id)))
        .cloned()
        .collect::<Vec<_>>();
    match matched.len() {
        1 => matched
            .into_iter()
            .next()
            .ok_or_else(|| Error::Other("AGT-BUCKET-021 no snapshot selected".to_string())),
        0 => Err(Error::Other(requested.map_or_else(
            || "AGT-BUCKET-021 no snapshot matches --host/--tag".to_string(),
            |id| format!("AGT-BUCKET-021 no snapshot starting with `{id}` matches --host/--tag"),
        ))),
        count => Err(Error::Other(format!(
            "AGT-BUCKET-021 {count} snapshots match --host/--tag; pass --snapshot <id>"
        ))),
    }
}

fn restore_object(context: &RestoreContext<'_>, key: &str, entry: &ManifestEntry) -> std::io::Result<()> {
    let RestoreContext {
        repo,
        store,
        handle,
        gate,
        nodes,
        part_size,
    } = context;
    let Some(node) = nodes.get(&PathBuf::from(&entry.path)) else {
        return Err(std::io::Error::other(format!(
            "object `{key}` is missing from the snapshot tree"
        )));
    };
    let permit = handle
        .block_on(gate.clone().acquire_owned())
        .map_err(std::io::Error::other)?;
    let size = entry.size;
    // taille de part réglée, agrandie au strict nécessaire pour que l'objet
    // tienne dans 10 000 parts (Must de bucket.sdd)
    let part = part_size_for(size, *part_size);
    let attributes = attributes_from(entry);

    if size == 0 || u64::try_from(part).is_ok_and(|part| size <= part) {
        // l'objet tient dans une part : écriture simple, en mémoire bornée par la part
        let capacity =
            usize::try_from(size).map_err(|_| std::io::Error::other("object size overflows usize"))?;
        let mut buffer = Vec::with_capacity(capacity);
        repo.dump(node, &mut buffer).map_err(std::io::Error::other)?;
        let dumped =
            u64::try_from(buffer.len()).map_err(|_| std::io::Error::other("dumped size overflows u64"))?;
        if dumped != size {
            return Err(std::io::Error::other(format!(
                "object `{key}` dumped to {dumped} bytes, manifest announces {size}"
            )));
        }
        let payload = Bytes::from(buffer);
        handle
            .block_on(retry_store("put", {
                let store = store.clone();
                let key = key.to_string();
                move || {
                    let store = store.clone();
                    let key = key.clone();
                    let payload = payload.clone();
                    let attributes = attributes.clone();
                    async move { store.put(&key, payload, &attributes).await }
                }
            }))
            .map_err(|err| std::io::Error::other(format!("writing `{key}` failed: {err}")))?;
    } else {
        // objet plus grand qu'une part : écriture en flux, jamais tout en mémoire
        let upload_id = handle
            .block_on(retry_store("create_multipart", {
                let store = store.clone();
                let key = key.to_string();
                move || {
                    let store = store.clone();
                    let key = key.clone();
                    let attributes = attributes.clone();
                    async move { store.create_multipart(&key, &attributes).await }
                }
            }))
            .map_err(|err| {
                std::io::Error::other(format!("creating the multipart upload of `{key}` failed: {err}"))
            })?;
        if let Err(err) = write_in_parts(context, node, key, size, part, &upload_id) {
            // toute erreur après la création abandonne l'upload : aucune part orpheline
            if let Err(abort_err) = handle.block_on(store.abort_multipart(key, &upload_id)) {
                tracing::warn!("aborting the multipart upload of `{key}` failed: {abort_err}");
            }
            return Err(err);
        }
    }

    let meta = handle
        .block_on(retry_store("head", {
            let store = store.clone();
            let key = key.to_string();
            move || {
                let store = store.clone();
                let key = key.clone();
                async move { store.head(&key).await }
            }
        }))
        .map_err(|err| std::io::Error::other(format!("verifying `{key}` failed: {err}")))?;
    if meta.size != size {
        return Err(std::io::Error::other(format!(
            "object `{key}` was written with {} bytes, expected {size}",
            meta.size
        )));
    }
    drop(permit);
    Ok(())
}

/// vide l'objet dans l'upload multipart ouvert : chaque part part dès qu'elle est
/// tamponnée, et l'ensemble doit faire exactement `size` octets.
fn write_in_parts(
    context: &RestoreContext<'_>,
    node: &Node,
    key: &str,
    size: u64,
    part_size: usize,
    upload_id: &str,
) -> std::io::Result<()> {
    let RestoreContext {
        repo, store, handle, ..
    } = context;
    let mut writer = PartWriter {
        handle,
        store: store.clone(),
        key: key.to_string(),
        upload_id: upload_id.to_string(),
        part_size,
        number: 0,
        buffer: BytesMut::new(),
        parts: Vec::new(),
        sent: 0,
    };
    repo.dump(node, &mut writer).map_err(std::io::Error::other)?;
    writer.flush().map_err(std::io::Error::other)?;
    if writer.sent != size {
        return Err(std::io::Error::other(format!(
            "object `{key}` dumped to {} bytes, manifest announces {size}",
            writer.sent
        )));
    }
    let store = store.clone();
    let key = key.to_string();
    let parts = std::mem::take(&mut writer.parts);
    let error_key = key.clone();
    handle
        .block_on(retry_store("complete_multipart", move || {
            let store = store.clone();
            let key = key.clone();
            let parts = parts.clone();
            async move { store.complete_multipart(&key, upload_id, &parts).await }
        }))
        .map_err(|err| {
            std::io::Error::other(format!(
                "completing the multipart upload of `{error_key}` failed: {err}"
            ))
        })
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Args, Debug)]
pub struct Parameters {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Copier le bucket (environnement `BUCKET_*`) dans le dépôt rustic
    /// (`RUSTIC_REPOSITORY`/`RUSTIC_PASSWORD`)
    Backup(BackupArgs),
    /// Réécrire le bucket cible à partir d'un snapshot du dépôt rustic
    Restore(RestoreArgs),
}

#[derive(Args, Debug)]
pub struct BackupArgs {
    /// Nom logique du bucket : regroupe les snapshots entre eux
    #[arg(long, value_name = "NAME")]
    pub host: String,
    /// Tag à graver sur le snapshot (répétable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tag: Vec<String>,
}

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// Nom logique du bucket : restreint la recherche à ses snapshots
    #[arg(long, value_name = "NAME")]
    pub host: Option<String>,
    /// Le snapshot doit porter ce tag (répétable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tag: Vec<String>,
    /// Identifiant du snapshot à restaurer (préfixe toléré)
    #[arg(long, value_name = "ID")]
    pub snapshot: Option<String>,
}

/// Point d'entrée de la sous-commande `agent bucket`.
///
/// # Errors
///
/// Les erreurs des réglages d'environnement (`AGT-BUCKET-001` à `AGT-BUCKET-003`)
/// et celles de `backup`/`restore`.
pub fn run(args: &Parameters) -> Result<()> {
    let settings = settings_from_env()?;
    let repo_settings = repository_from_env()?;
    let limits = limits_from_env();
    let limits = limits?;
    let store = build_store(&settings)?;
    execute(&args.command, store, &repo_settings, limits)
}

/// Exécute la sous-commande sur un thread dédié portant son propre runtime.
///
/// Le runtime est seulement « entré » (`enter`), jamais piloté par ce thread :
/// `rustic_core` est synchrone et son client HTTP (dépôts `rclone:` et `rest:`)
/// panique s'il est appelé depuis un contexte asynchrone. Les appels au stockage
/// passent par `Handle::block_on`.
fn execute(
    command: &Commands,
    store: Arc<dyn BucketStore>,
    repo_settings: &RepositorySettings,
    limits: Limits,
) -> Result<()> {
    // Le dépôt (et son `rclone serve`) est refermé quand `backup`/`restore`
    // rendent la main, y compris sur erreur.
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            // créé et détruit ici : détruire un runtime depuis `#[tokio::main]` panique
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| Error::Other(format!("AGT-BUCKET-005 building the runtime failed: {err}")))?;
            let _context = runtime.enter();
            match command {
                Commands::Backup(args) => {
                    let report = backup(
                        &store,
                        &repo_settings.repository,
                        &repo_settings.password,
                        &BackupRequest {
                            host: args.host.clone(),
                            tags: args.tag.clone(),
                            limits,
                        },
                    )?;
                    println!(
                        "bucket backup: host={} objects={} bytes={} re-read={} \
                         disappeared={} snapshot={}",
                        args.host,
                        report.objects,
                        report.bytes,
                        report.re_read,
                        report.disappeared,
                        report.snapshot
                    );
                }
                Commands::Restore(args) => {
                    let report = restore(
                        store,
                        &repo_settings.repository,
                        &repo_settings.password,
                        &RestoreRequest {
                            host: args.host.clone(),
                            tags: args.tag.clone(),
                            snapshot: args.snapshot.clone(),
                            limits,
                        },
                    )?;
                    println!(
                        "bucket restore: host={} snapshot={} objects={} bytes={}",
                        args.host.as_deref().unwrap_or("-"),
                        report.snapshot,
                        report.objects,
                        report.bytes
                    );
                }
            }
            Ok(())
        });
        match worker.join() {
            Ok(result) => result,
            Err(err) => Err(Error::Other(format!(
                "AGT-BUCKET-006 the bucket worker died: {err:?}"
            ))),
        }
    })
}

// ---------------------------------------------------------------------------
// Tests — un par Scenario de bucket.sdd, sans réseau ni serveur (hors scénario
// sur le protocole S3, qui s'appuie sur un faux serveur TCP brut)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// `backup` hors du contexte asynchrone du test, comme en production.
    async fn backup(
        store: Arc<dyn BucketStore>,
        repository: &str,
        password: &str,
        request: &BackupRequest,
    ) -> Result<BackupReport> {
        let (repository, password, request) = (repository.to_string(), password.to_string(), request.clone());
        tokio::task::spawn_blocking(move || super::backup(&store, &repository, &password, &request))
            .await
            .expect("le thread de sauvegarde ne panique pas")
    }

    /// Un dépôt distant passe par le client HTTP bloquant de rustic : la commande
    /// doit rendre son erreur, pas mourir d'un « runtime dans un runtime ».
    #[tokio::test]
    async fn remote_repository_does_not_panic() {
        // 403 à tout : refus définitif, sans les reprises d'une connexion refusée
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port libre");
        let address = listener.local_addr().expect("adresse");
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut request);
                let _ = std::io::Write::write_all(
                    &mut stream,
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let settings = RepositorySettings {
            repository: format!("rest:http://{address}/"),
            password: PASSWORD.to_string(),
        };
        let backup = Commands::Backup(BackupArgs {
            host: "h1".to_string(),
            tag: Vec::new(),
        });
        let restore = Commands::Restore(RestoreArgs {
            host: None,
            tag: Vec::new(),
            snapshot: None,
        });
        for (command, code) in [(backup, "AGT-BUCKET-011"), (restore, "AGT-BUCKET-020")] {
            let error =
                execute(&command, FakeStore::new(), &settings, test_limits()).expect_err("dépôt injoignable");
            assert!(error.to_string().contains(code), "{error}");
        }
    }
    use std::{
        fmt::Write as _,
        sync::atomic::{AtomicU64, Ordering},
    };

    const PASSWORD: &str = "mot-de-passe-de-test";

    /// Un upload multipart en cours : clé, attributs, parts par numéro.
    type FakeUpload = (String, ObjectAttributes, BTreeMap<i32, Vec<u8>>);

    /// Store en mémoire gardant les clés brutes, avec injecteurs de pannes :
    /// disparition (clés rendues absentes après le listing) et troncature (GET
    /// délivrant moins d'octets que la taille annoncée). Compte aussi les GET de
    /// contenu.
    #[derive(Debug, Default)]
    struct FakeStore {
        objects: Mutex<BTreeMap<String, (Vec<u8>, ObjectAttributes)>>,
        missing: Mutex<std::collections::HashSet<String>>,
        /// Clés dont le HEAD réussit mais le GET rend `NotFound` : supprimées
        /// entre le HEAD et la lecture.
        missing_on_get: Mutex<std::collections::HashSet<String>>,
        truncate: Mutex<Option<(String, usize)>>,
        /// Uploads multipart en cours : identifiant → (clé, attributs, parts par numéro).
        uploads: Mutex<BTreeMap<String, FakeUpload>>,
        /// Taille de chaque part envoyée, dans l'ordre.
        parts: Mutex<Vec<(String, usize)>>,
        /// Clés dont l'upload multipart a été abandonné.
        aborted: Mutex<Vec<String>>,
        /// Clé dont chaque part échoue toujours.
        fail_parts: Mutex<Option<String>>,
        gets: AtomicU64,
    }

    impl FakeStore {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn arm_missing(&self, key: &str) {
            lock(&self.missing).insert(key.to_string());
        }

        fn arm_missing_on_get(&self, key: &str) {
            lock(&self.missing_on_get).insert(key.to_string());
        }

        fn arm_truncation(&self, key: &str, bytes: usize) {
            *lock(&self.truncate) = Some((key.to_string(), bytes));
        }

        fn arm_part_failure(&self, key: &str) {
            *lock(&self.fail_parts) = Some(key.to_string());
        }

        /// Taille de chaque part envoyée pour une clé, dans l'ordre.
        fn part_sizes(&self, key: &str) -> Vec<usize> {
            lock(&self.parts)
                .iter()
                .filter(|(part_key, _)| part_key == key)
                .map(|(_, size)| *size)
                .collect()
        }

        /// Clés dont l'upload multipart a été abandonné.
        fn aborts(&self) -> Vec<String> {
            lock(&self.aborted).clone()
        }

        fn get_count(&self) -> u64 {
            self.gets.load(Ordering::Relaxed)
        }

        fn put_bytes(&self, key: &str, bytes: &[u8]) {
            lock(&self.objects).insert(key.to_string(), (bytes.to_vec(), ObjectAttributes::default()));
        }

        fn put_with_attributes(&self, key: &str, bytes: &[u8], attributes: ObjectAttributes) {
            lock(&self.objects).insert(key.to_string(), (bytes.to_vec(), attributes));
        }

        fn delete_key(&self, key: &str) {
            lock(&self.objects).remove(key);
        }

        fn object(&self, key: &str) -> Option<(Vec<u8>, ObjectAttributes)> {
            lock(&self.objects).get(key).cloned()
        }
    }

    #[async_trait]
    impl BucketStore for FakeStore {
        async fn list_all(&self) -> Result<Vec<ListedObject>> {
            let mut objects: Vec<ListedObject> = lock(&self.objects)
                .iter()
                .map(|(key, (bytes, _))| ListedObject {
                    key: key.clone(),
                    size: u64::try_from(bytes.len()).unwrap_or_default(),
                    mtime: Some(fake_mtime()),
                })
                .collect();
            objects.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(objects)
        }

        async fn head(&self, key: &str) -> Result<HeadMeta, StoreError> {
            if lock(&self.missing).contains(key) {
                return Err(StoreError::NotFound);
            }
            let (bytes, attributes) = self.object(key).ok_or(StoreError::NotFound)?;
            Ok(HeadMeta {
                size: u64::try_from(bytes.len()).unwrap_or_default(),
                etag: Some(format!("\"{}\"", object_path(key))),
                attributes,
            })
        }

        async fn get(&self, key: &str) -> Result<OpenObject, StoreError> {
            if lock(&self.missing).contains(key) || lock(&self.missing_on_get).contains(key) {
                return Err(StoreError::NotFound);
            }
            let (bytes, _) = self.object(key).ok_or(StoreError::NotFound)?;
            self.gets.fetch_add(1, Ordering::Relaxed);
            let announced = u64::try_from(bytes.len()).unwrap_or_default();
            let truncated = lock(&self.truncate).clone();
            let data = if let Some((truncated_key, count)) = truncated
                && truncated_key == key
            {
                bytes.iter().take(count).copied().collect::<Vec<u8>>()
            } else {
                bytes
            };
            let stream = futures_util::stream::iter([Ok::<Bytes, Error>(Bytes::from(data))]).boxed();
            Ok(OpenObject {
                size: announced,
                stream,
            })
        }

        async fn put(
            &self,
            key: &str,
            payload: Bytes,
            attributes: &ObjectAttributes,
        ) -> Result<(), StoreError> {
            lock(&self.objects).insert(key.to_string(), (payload.to_vec(), attributes.clone()));
            Ok(())
        }

        async fn create_multipart(
            &self,
            key: &str,
            attributes: &ObjectAttributes,
        ) -> Result<String, StoreError> {
            let upload_id = format!("upload-{key}");
            lock(&self.uploads).insert(
                upload_id.clone(),
                (key.to_string(), attributes.clone(), BTreeMap::new()),
            );
            Ok(upload_id)
        }

        async fn upload_part(
            &self,
            key: &str,
            upload_id: &str,
            number: i32,
            payload: Bytes,
        ) -> Result<String, StoreError> {
            if lock(&self.fail_parts).as_deref() == Some(key) {
                return Err(StoreError::Other(Error::Other(format!(
                    "injected failure on a part of `{key}`"
                ))));
            }
            lock(&self.parts).push((key.to_string(), payload.len()));
            if let Some((_, _, parts)) = lock(&self.uploads).get_mut(upload_id) {
                parts.insert(number, payload.to_vec());
            }
            Ok(format!("etag-{number}"))
        }

        async fn complete_multipart(
            &self,
            _key: &str,
            upload_id: &str,
            _parts: &[(i32, String)],
        ) -> Result<(), StoreError> {
            let (object_key, attributes, parts) = lock(&self.uploads).remove(upload_id).ok_or_else(|| {
                StoreError::Other(Error::Other(format!("unknown multipart upload `{upload_id}`")))
            })?;
            let mut content = Vec::new();
            for (_, part) in parts {
                content.extend_from_slice(&part);
            }
            lock(&self.objects).insert(object_key, (content, attributes));
            Ok(())
        }

        async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
            lock(&self.uploads).remove(upload_id);
            lock(&self.aborted).push(key.to_string());
            Ok(())
        }
    }

    /// Date de modification fixe des objets du faux store : identique à chaque
    /// listing, le repérage d'inchangé reste déterministe.
    fn fake_mtime() -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_704_067_200).unwrap() // 2024-01-01T00:00:00Z
    }

    fn store_bytes(store: &FakeStore, key: &str) -> Option<Vec<u8>> {
        store.object(key).map(|(bytes, _)| bytes)
    }

    async fn listed_keys(store: &FakeStore) -> Vec<String> {
        let mut keys: Vec<String> = store
            .list_all()
            .await
            .unwrap()
            .into_iter()
            .map(|object| object.key)
            .collect();
        keys.sort();
        keys
    }

    fn test_limits() -> Limits {
        Limits {
            read_concurrency: 2,
            write_concurrency: 2,
            part_size: MIN_PART_SIZE,
        }
    }

    fn test_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let repository = dir.path().to_string_lossy().into_owned();
        (dir, repository)
    }

    fn open_test_repo(repository: &str) -> Repository<rustic_core::IndexedFullStatus> {
        open_repository_indexed(repository, PASSWORD).unwrap()
    }

    fn backup_request(host: &str) -> BackupRequest {
        BackupRequest {
            host: host.to_string(),
            tags: vec![],
            limits: test_limits(),
        }
    }

    fn restore_request(snapshot: String) -> RestoreRequest {
        RestoreRequest {
            host: Some("h1".to_string()),
            tags: vec![],
            snapshot: Some(snapshot),
            limits: test_limits(),
        }
    }

    // Scenario: second passage sans changement
    #[tokio::test]
    async fn scenario_second_passage_sans_changement() {
        let source = FakeStore::new();
        source.put_bytes("a.txt", b"content-a");
        source.put_bytes("dir/b.txt", b"content-b");
        let (_repo_dir, repository) = test_repo();

        let first = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(first.objects, 2);
        assert_eq!(first.re_read, 2);
        assert_eq!(first.disappeared, 0);
        assert_eq!(source.get_count(), 2);

        let second = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        // aucun objet n'est relu…
        assert_eq!(second.re_read, 0);
        assert_eq!(source.get_count(), 2);
        // …et un nouveau snapshot complet est écrit
        assert_eq!(second.objects, 2);
        assert_ne!(second.snapshot, first.snapshot);
        let repo = open_test_repo(&repository);
        let snapshots = repo.get_all_snapshots().unwrap();
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots.iter().all(|snap| snap.hostname == "h1"));

        // le second snapshot restaure l'intégralité
        let destination = FakeStore::new();
        let report = restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(second.snapshot.clone()),
        )
        .unwrap();
        assert_eq!(report.objects, 2);
        assert_eq!(listed_keys(&destination).await, vec!["a.txt", "dir/b.txt"]);
        assert_eq!(store_bytes(&destination, "a.txt"), Some(b"content-a".to_vec()));
        assert_eq!(
            store_bytes(&destination, "dir/b.txt"),
            Some(b"content-b".to_vec())
        );
    }

    // Scenario: clés hostiles
    #[tokio::test]
    async fn scenario_cles_hostiles() {
        let long_key = "k".repeat(900);
        let keys = ["a", "a/b", "d/", "x/../y", long_key.as_str()];
        let source = FakeStore::new();
        for (index, key) in keys.iter().enumerate() {
            source.put_bytes(key, format!("contenu-{index}").as_bytes());
        }
        let source_keys = listed_keys(&source).await;
        assert_eq!(source_keys.len(), 5, "les cinq clés sont distinctes au listing");
        let (_repo_dir, repository) = test_repo();

        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(report.objects, 5);

        let destination = FakeStore::new();
        let restored = restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot.clone()),
        )
        .unwrap();
        assert_eq!(restored.objects, 5);
        // les clés listées côté cible sont identiques à celles du source
        assert_eq!(listed_keys(&destination).await, source_keys);
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(
                store_bytes(&destination, key),
                Some(format!("contenu-{index}").into_bytes()),
                "clé `{key:?}` restaurée à l'identique"
            );
        }
    }

    // Scenario: métadonnées
    #[tokio::test]
    async fn scenario_metadonnees() {
        let source = FakeStore::new();
        let attributes = ObjectAttributes {
            content_type: Some("text/plain".to_string()),
            user_metadata: BTreeMap::from([("x-custom".to_string(), "valeur".to_string())]),
            ..ObjectAttributes::default()
        };
        source.put_with_attributes("doc.txt", b"hello", attributes);
        let (_repo_dir, repository) = test_repo();

        backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        let second = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(second.re_read, 0);

        let destination = FakeStore::new();
        restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(second.snapshot.clone()),
        )
        .unwrap();
        let head = destination.head("doc.txt").await.unwrap();
        assert_eq!(head.attributes.content_type.as_deref(), Some("text/plain"));
        assert_eq!(
            head.attributes.user_metadata.get("x-custom").map(String::as_str),
            Some("valeur")
        );
    }

    // Scenario: objet supprimé pendant la sauvegarde
    #[tokio::test]
    async fn scenario_objet_supprime_pendant_la_sauvegarde() {
        let source = FakeStore::new();
        source.put_bytes("keep.txt", b"keep");
        source.put_bytes("doomed.txt", b"doomed");
        source.arm_missing("doomed.txt");
        let (_repo_dir, repository) = test_repo();

        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(report.disappeared, 1);
        assert_eq!(report.objects, 1);

        // l'objet est absent du manifeste : la restauration ne le ramène pas
        let destination = FakeStore::new();
        restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot),
        )
        .unwrap();
        assert_eq!(store_bytes(&destination, "keep.txt"), Some(b"keep".to_vec()));
        assert_eq!(store_bytes(&destination, "doomed.txt"), None);
    }

    // Scenario: objet supprimé pendant la sauvegarde — supprimé entre le HEAD et
    // le GET : la sauvegarde réussit, l'objet est absent du manifeste, un seul
    // snapshot reste, et il se restaure sans cette clé
    #[tokio::test]
    async fn scenario_objet_supprime_entre_head_et_get() {
        let source = FakeStore::new();
        source.put_bytes("keep.txt", b"keep");
        source.put_bytes("gone.txt", b"gone");
        source.arm_missing_on_get("gone.txt");
        let (_repo_dir, repository) = test_repo();

        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(report.disappeared, 1);
        assert_eq!(report.objects, 1);

        // un seul snapshot : le snapshot partiel a été remplacé, pas laissé derrière
        let repo = open_test_repo(&repository);
        let snapshots = repo.get_all_snapshots().unwrap();
        assert_eq!(snapshots.len(), 1, "un seul snapshot reste");

        // le restaurer ne ramène pas la clé disparue
        let destination = FakeStore::new();
        restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot),
        )
        .unwrap();
        assert_eq!(store_bytes(&destination, "keep.txt"), Some(b"keep".to_vec()));
        assert_eq!(store_bytes(&destination, "gone.txt"), None);
    }

    // Scenario: lecture tronquée
    #[tokio::test]
    async fn scenario_lecture_tronquee() {
        let source = FakeStore::new();
        source.put_bytes("trunc.txt", &[b'x'; 100]);
        source.arm_truncation("trunc.txt", 40);
        let (_repo_dir, repository) = test_repo();

        let error = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("AGT-BUCKET-014"),
            "erreur identifiée : {error}"
        );

        // aucun nouveau snapshot ne reste
        let repo = open_test_repo(&repository);
        assert_eq!(repo.get_all_snapshots().unwrap(), Vec::<SnapshotFile>::new());
    }

    // Scenario: objet supprimé entre deux sauvegardes
    #[tokio::test]
    async fn scenario_objet_supprime_entre_deux_sauvegardes() {
        let source = FakeStore::new();
        source.put_bytes("x.txt", b"bye");
        source.put_bytes("y.txt", b"stay");
        let (_repo_dir, repository) = test_repo();

        let first = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(first.objects, 2);

        source.delete_key("x.txt");
        let second = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(second.objects, 1);

        // le premier snapshot restauré fait revenir l'objet
        let destination = FakeStore::new();
        restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(first.snapshot.clone()),
        )
        .unwrap();
        assert_eq!(store_bytes(&destination, "x.txt"), Some(b"bye".to_vec()));
        assert_eq!(store_bytes(&destination, "y.txt"), Some(b"stay".to_vec()));
    }

    // Must : un bucket vide produit quand même un snapshot
    #[tokio::test]
    async fn scenario_bucket_vide() {
        let source = FakeStore::new();
        let (_repo_dir, repository) = test_repo();
        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(report.objects, 0);
        let repo = open_test_repo(&repository);
        assert_eq!(repo.get_all_snapshots().unwrap().len(), 1);

        let destination = FakeStore::new();
        let restored = restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot.clone()),
        )
        .unwrap();
        assert_eq!(restored.objects, 0);
        assert_eq!(listed_keys(&destination).await, Vec::<String>::new());
    }

    // Must : la restauration ne crée jamais de dépôt — dépôt absent => AGT-BUCKET-020
    #[tokio::test]
    async fn restore_never_creates_the_repository() {
        let source = FakeStore::new();
        source.put_bytes("a.txt", b"content");
        let (repo_dir, repository) = test_repo();
        // aucun dépôt n'a jamais été écrit dans ce répertoire
        let error = restore(source, &repository, PASSWORD, &RestoreRequest {
            host: Some("h1".to_string()),
            tags: vec![],
            snapshot: None,
            limits: test_limits(),
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("AGT-BUCKET-020"),
            "erreur identifiée : {error}"
        );
        // le répertoire ne contient toujours aucun dépôt
        assert!(repo_dir.path().read_dir().unwrap().next().is_none());
    }

    // Must : un snapshot sans `manifest.json` est une erreur à la restauration
    // (AGT-BUCKET-022), alors qu'à la sauvegarde un parent sans manifeste reste toléré
    #[tokio::test]
    async fn restore_requires_a_manifest() {
        let source = FakeStore::new();
        source.put_bytes("a.txt", b"content");
        let (_repo_dir, repository) = test_repo();
        // archive manuelle : un snapshot sans fichier `manifest.json`
        {
            let repo = open_test_repo(&repository);
            let gate = Arc::new(Semaphore::new(2));
            let object = ListedObject {
                key: "a.txt".to_string(),
                size: 7,
                mtime: Some(fake_mtime()),
            };
            let entry = ManifestEntry {
                path: format!("/{}", object_path("a.txt")),
                size: 7,
                ..ManifestEntry::default()
            };
            let store: Arc<dyn BucketStore> = source.clone();
            let vanished = Arc::new(Mutex::new(HashSet::new()));
            let entries = vec![read_source_entry(&store, &object, &gate, &entry, &vanished)];
            let mut snapshot_options = SnapshotOptions::default();
            snapshot_options.host = Some("h1".to_string());
            let snapshot = snapshot_options.to_snapshot().unwrap();
            repo.archive(&BackupOptions::default(), &ObjectSource { entries }, snapshot, &[
                PathBuf::from("/"),
            ])
            .unwrap();
        }
        let error = restore(source, &repository, PASSWORD, &RestoreRequest {
            host: Some("h1".to_string()),
            tags: vec![],
            snapshot: None,
            limits: test_limits(),
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("AGT-BUCKET-022"),
            "erreur identifiée : {error}"
        );
    }

    // Pure : chemin dérivé de l'empreinte de la clé
    #[test]
    fn object_path_is_derived_from_the_key_fingerprint() {
        assert_eq!(object_path("a"), object_path("a"));
        assert_ne!(object_path("a"), object_path("b"));
        assert!(!object_path("x/../y").contains(".."));
        let long_key = "k".repeat(900);
        assert!(!object_path(&long_key).contains(&long_key));
        assert!(object_path(&long_key).len() < 100);
    }

    // Pur : les clés hostiles traversent le stockage à l'identique, sans
    // normalisation (le faux store garde les clés brutes)
    #[tokio::test]
    async fn hostile_keys_pass_through_the_store_unchanged() {
        let keys = ["dossier/", "a//b", "x/../y", "a", "d/"];
        let store = FakeStore::new();
        for (index, key) in keys.iter().enumerate() {
            store.put_bytes(key, format!("contenu-{index}").as_bytes());
        }
        let mut listed = listed_keys(&store).await;
        let mut expected: Vec<String> = keys.iter().map(ToString::to_string).collect();
        listed.sort();
        expected.sort();
        assert_eq!(listed, expected, "le listing rend les clés brutes");
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(
                store_bytes(&store, key),
                Some(format!("contenu-{index}").into_bytes()),
                "clé `{key:?}` lue à l'identique"
            );
        }
    }

    // Pure : le manifeste survit à la sérialisation
    #[test]
    fn manifest_roundtrips() {
        let manifest = Manifest {
            entries: BTreeMap::from([("clé".to_string(), ManifestEntry {
                path: "/objects/ab/cd".to_string(),
                size: 12,
                etag: Some("\"etag\"".to_string()),
                content_type: Some("text/plain".to_string()),
                content_disposition: None,
                content_encoding: None,
                cache_control: Some("max-age=60".to_string()),
                user_metadata: BTreeMap::from([("x-custom".to_string(), "valeur".to_string())]),
            })]),
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        assert_eq!(serde_json::from_slice::<Manifest>(&bytes).unwrap(), manifest);
    }

    // Must : la restauration écrit en flux, en au plus 10 000 parts — ici un objet
    // de 25 Mio avec une part réglée à 5 Mio donne 5 parts de 5 Mio, contenu identique
    #[tokio::test]
    async fn restore_streams_large_object_in_parts() {
        let source = FakeStore::new();
        let big = vec![b'x'; 25 * 1024 * 1024];
        source.put_bytes("big.bin", &big);
        let (_repo_dir, repository) = test_repo();
        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();
        assert_eq!(report.objects, 1);

        let destination = FakeStore::new();
        let restored = restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot),
        )
        .unwrap();
        assert_eq!(restored.objects, 1);
        assert_eq!(
            destination.part_sizes("big.bin"),
            vec![5 * 1024 * 1024; 5],
            "cinq parts de 5 Mio"
        );
        assert_eq!(store_bytes(&destination, "big.bin"), Some(big));
    }

    // Must : toute erreur après la création de l'upload abandonne le multipart.
    // Runtime multi-thread : `restore` bloque son thread appelant ; les sleeps de
    // `retry_store` (sur les threads de restauration) ont besoin qu'un autre worker
    // pilote le timer du runtime — sinon le premier essai rejoué ne se réveille jamais.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failed_part_aborts_the_multipart_upload() {
        let source = FakeStore::new();
        let big = vec![b'y'; 12 * 1024 * 1024];
        source.put_bytes("big.bin", &big);
        let (_repo_dir, repository) = test_repo();
        let report = backup(source.clone(), &repository, PASSWORD, &backup_request("h1"))
            .await
            .unwrap();

        let destination = FakeStore::new();
        destination.arm_part_failure("big.bin");
        let error = restore(
            destination.clone(),
            &repository,
            PASSWORD,
            &restore_request(report.snapshot),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("AGT-BUCKET-023"),
            "erreur identifiée : {error}"
        );
        let aborts = destination.aborts();
        assert!(
            aborts.iter().any(|key| key == "big.bin"),
            "l'upload multipart a été abandonné : {aborts:?}"
        );
        assert!(store_bytes(&destination, "big.bin").is_none());
    }

    // Pur : taille de part = max(réglée, ceil(taille / 10 000)), aux bornes
    #[test]
    fn part_size_for_bounds() {
        let configured = MAX_PART_SIZE;
        // en dessous de 10 000 parts : la taille réglée
        assert_eq!(part_size_for(0, configured), configured);
        assert_eq!(part_size_for(1, configured), configured);
        // exactement 10 000 parts : la taille réglée
        let full = u64::try_from(MAX_PARTS).unwrap() * u64::try_from(configured).unwrap();
        assert_eq!(part_size_for(full, configured), configured);
        // un octet de plus : la taille grandit d'un octet
        assert_eq!(part_size_for(full + 1, configured), configured + 1);
        // 5 Tio : tient dans exactement 10 000 parts
        let five_tib = 5u64 * 1024 * 1024 * 1024 * 1024 * 1024;
        let part = part_size_for(five_tib, MIN_PART_SIZE);
        assert_eq!(
            part,
            usize::try_from(five_tib.div_ceil(u64::try_from(MAX_PARTS).unwrap())).unwrap()
        );
        assert!(part >= MIN_PART_SIZE);
        assert!((part as u128) * u128::try_from(MAX_PARTS).unwrap() >= u128::from(five_tib));
        // la taille réglée l'emporte quand elle est déjà suffisante
        let big_configured = 512 * 1024 * 1024;
        assert_eq!(part_size_for(1024, big_configured), big_configured);
    }

    // -------------------------------------------------------------------------
    // Faux serveur S3 sur TCP brut : ce qui part réellement sur le réseau
    // -------------------------------------------------------------------------

    /// Faux serveur S3 minimal : répond au listing, aux HEAD et aux GET d'un jeu
    /// de clés fixe, et consigne la cible **brute** de chaque requête reçue —
    /// les octets réellement posés sur le réseau, sans normalisation du client
    /// HTTP ni du serveur.
    struct FakeS3 {
        endpoint: String,
        bucket: String,
        recorded: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl FakeS3 {
        /// Démarre le serveur sur un port éphémère ; chaque clé est associée à
        /// un contenu fixe.
        fn spawn(bucket: &str, keys: &[(&str, &[u8])]) -> Arc<Self> {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let fixed: Vec<(String, Vec<u8>)> = keys
                .iter()
                .map(|(key, content)| (key.to_string(), content.to_vec()))
                .collect();
            let recorded_for_server = Arc::clone(&recorded);
            let bucket = bucket.to_string();
            let bucket_for_server = bucket.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let recorded = Arc::clone(&recorded_for_server);
                    let fixed = fixed.clone();
                    let bucket = bucket_for_server.clone();
                    std::thread::spawn(move || serve_connection(stream, &bucket, &fixed, &recorded));
                }
            });
            Arc::new(Self {
                endpoint: format!("http://{addr}"),
                bucket,
                recorded,
            })
        }

        /// Cibles brutes des requêtes de lecture d'objet (HEAD et GET), triées
        /// et dédupliquées.
        fn read_targets(&self) -> Vec<String> {
            let prefix = format!("/{}/", self.bucket);
            let mut targets: Vec<String> = lock(&self.recorded)
                .iter()
                .filter(|(method, target)| {
                    (method == "GET" || method == "HEAD")
                        && target.starts_with(&prefix)
                        && !target.contains("list-type")
                })
                .map(|(_, target)| target.split(['?', '#']).next().unwrap_or_default().to_string())
                .collect();
            targets.sort();
            targets.dedup();
            targets
        }
    }

    /// Sert une connexion HTTP/1.1 en boucle (keep-alive) jusqu'à sa fermeture.
    fn serve_connection(
        mut stream: std::net::TcpStream,
        bucket: &str,
        keys: &[(String, Vec<u8>)],
        recorded: &Mutex<Vec<(String, String)>>,
    ) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            // En-têtes jusqu'à la séquence vide, puis le corps annoncé.
            let header_end = loop {
                if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position;
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                }
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let mut words = head.lines().next().unwrap_or_default().split_whitespace();
            let method = words.next().unwrap_or_default().to_string();
            let target = words.next().unwrap_or_default().to_string();
            let content_length = head
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while buffer.len() < header_end.saturating_add(4).saturating_add(content_length) {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                }
            }

            lock(recorded).push((method.clone(), target.clone()));
            let path = target.split(['?', '#']).next().unwrap_or_default().to_string();
            let query = target.split_once('?').map_or("", |(_, rest)| rest);
            let prefix = format!("/{bucket}/");
            // Le listing part sur `/bucket` ou `/bucket/` selon le client.
            let listing = method == "GET"
                && query.contains("list-type=2")
                && (path == format!("/{bucket}") || path == prefix);
            let response = if listing {
                listing_response(keys)
            } else if (method == "GET" || method == "HEAD")
                && let Some((_, content)) = path
                    .strip_prefix(&prefix)
                    .and_then(|key| keys.iter().find(|(known, _)| known == key))
            {
                object_response(&method, content)
            } else {
                not_found_response()
            };
            if stream.write_all(&response).is_err() || stream.flush().is_err() {
                return;
            }
            buffer.clear();
        }
    }

    /// XML `ListObjectsV2` complet : les clés partent telles quelles, sans échappement.
    fn listing_response(keys: &[(String, Vec<u8>)]) -> Vec<u8> {
        let mut contents = String::new();
        for (key, content) in keys {
            let _ = write!(
                contents,
                "<Contents><Key>{key}</Key>\
                 <LastModified>2024-01-01T00:00:00.000Z</LastModified>\
                 <ETag>&quot;faux&quot;</ETag><Size>{}</Size>\
                 <StorageClass>STANDARD</StorageClass></Contents>",
                content.len()
            );
        }
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>testbucket</Name><Prefix></Prefix><KeyCount>{}</KeyCount>\
             <MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>{contents}\
             </ListBucketResult>",
            keys.len()
        );
        http_response(200, "application/xml", xml.as_bytes(), "GET")
    }

    /// Objet : HEAD sans corps, GET avec.
    fn object_response(method: &str, content: &[u8]) -> Vec<u8> {
        let mut response = http_response(200, "application/octet-stream", content, method);
        let extra = "ETag: \"faux\"\r\nLast-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\n";
        let position = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or(response.len());
        response.splice(position..position, extra.as_bytes().to_vec());
        response
    }

    fn not_found_response() -> Vec<u8> {
        http_response(404, "application/xml", b"", "GET")
    }

    fn http_response(status: u16, content_type: &str, body: &[u8], method: &str) -> Vec<u8> {
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            _ => "Error",
        };
        let mut response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        )
        .into_bytes();
        if method == "GET" {
            response.extend_from_slice(body);
        }
        response
    }

    // Scenario: clés hostiles sur le protocole S3.
    // Runtime multi-thread : `repo.archive` est synchrone et bloque un worker ;
    // les lectures réseau des threads rustic (`handle.block_on`) ont besoin que
    // les autres workers pilotent le driver I/O du runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scenario_cles_hostiles_sur_le_protocole_s3() {
        let server = FakeS3::spawn("testbucket", &[
            ("dossier/", b"contenu-dossier"),
            ("a//b", b"contenu-a-slash-slash-b"),
            ("x/../y", b"contenu-x-parent-y"),
        ]);
        let settings = Settings {
            endpoint: server.endpoint.clone(),
            region: "us-east-1".to_string(),
            bucket: "testbucket".to_string(),
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
        };
        let store = build_store(&settings).unwrap();
        let (_repo_dir, repository) = test_repo();
        let report = backup(store, &repository, PASSWORD, &backup_request("h1"))
            .await
            .expect("la sauvegarde des clés hostiles doit réussir");
        assert_eq!(report.objects, 3);

        // Ce qui part réellement sur le réseau : les cibles brutes des lectures.
        let targets = server.read_targets();
        assert_eq!(
            targets,
            vec!["/testbucket/a//b", "/testbucket/dossier/", "/testbucket/x/../y",],
            "les requêtes de lecture portent exactement les clés brutes"
        );
    }
}
