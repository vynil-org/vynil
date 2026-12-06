# Architecture technique — vynil-mcp

## Choix de transport

Le serveur implémente **HTTP Streamable POST-only** (spec MCP 2024-11-05) :

```
POST /mcp   ← toutes les requêtes JSON-RPC (initialize, tools/list, tools/call)
```

**Pourquoi POST-only, pas de SSE ?**  
Les tools exposés sont tous de type request/response synchrone. Il n'y a pas de notifications server-initiated. La complexité du transport SSE (`GET /mcp` avec `text/event-stream`) n'apporte rien et complique le déploiement derrière un proxy ou un load-balancer.

**Pourquoi pas stdio ?**  
stdio ne supporte pas l'authentification. L'accès à des données métier sans auth est inacceptable.

---

## Flux de requête

```
Client MCP
    │
    │  POST /mcp
    │  Authorization: Bearer <jwt>
    ▼
┌─────────────────────────────────────────────┐
│  axum Router (src/lib.rs)                   │
│                                             │
│  ┌─────────────────────────────────────┐    │
│  │  require_auth middleware (src/auth) │    │
│  │  1. Extrait le Bearer token         │    │
│  │  2. Valide la signature via JWKS    │    │
│  │  3. Vérifie iss + aud              │    │
│  │  4. Vérifie les groupes → AccessLevel│  │
│  │  5. Injecte AuthInfo dans extensions│    │
│  └────────────────┬────────────────────┘    │
│                   │                         │
│  ┌────────────────▼────────────────────┐    │
│  │  mcp::handle (src/mcp.rs)           │    │
│  │  Dispatch JSON-RPC :                │    │
│  │  • initialize  → serverInfo         │    │
│  │  • tools/list  → liste des tools    │    │
│  │  • tools/call  → handler du tool    │    │
│  │  • *           → -32601 not found   │    │
│  └─────────────────────────────────────┘    │
└─────────────────────────────────────────────┘
```

---

## Authentification OAuth 2.1 / OIDC

### Flux JWKS

```
Première requête (ou après 1h de cache) :
  1. GET <oidc_issuer>/.well-known/openid-configuration  → jwks_uri
  2. GET <jwks_uri>                                      → JwkSet

Validation du JWT :
  3. Décode le header JWT → kid
  4. Trouve la JWK correspondante dans le cache
  5. Vérifie RS256, iss, aud
  6. Extrait sub + groups
```

Le JWKS est mis en cache 1 heure (`JWKS_CACHE_TTL`). En cas d'expiration, le cache se rafraîchit de manière transparente avant la prochaine validation.

### Contrôle d'accès par groupes

```
JWT claim "groups" : ["kubernetes-admin", ...]
         │
         ▼
  check_access()
         │
         ├── groups ∩ admin_groups  → AccessLevel::Admin
         ├── groups ∩ read_groups   → AccessLevel::Read
         └── aucun match            → 403 Forbidden
```

Les groupes sont configurés via `--auth-groups-admin` et `--auth-groups-read` (valeurs séparées par des virgules).

### Réponses d'erreur

| Situation | Code HTTP | Header `WWW-Authenticate` |
|-----------|-----------|--------------------------|
| Pas de token / malformé | 401 | Oui |
| Token invalide / expiré | 401 | Oui |
| Clé JWKS introuvable | 401 | Oui |
| Algorithme non supporté | 401 | Oui |
| Groupes insuffisants | 403 | Non |

---

## Mode JWT auto-signé (cert-manager)

Mode d'authentification intermédiaire entre `static_token` et OIDC, activé par `--local-jwt`.
Conçu pour un MCP tournant en cluster Kubernetes sans fournisseur OIDC disponible : plus sûr
qu'un secret partagé statique, sans la dépendance à un IdP externe.

**Principe :**

- cert-manager provisionne une keypair ECDSA P-256 dédiée à la signature (Secret avec
  `tls.key` / `tls.crt`).
- Au démarrage, le MCP mint deux JWT **ES256** — un par rôle — en plaçant le groupe
  correspondant dans le claim `groups`, ce qui réutilise `check_access` sans logique
  nouvelle. `iss` / `aud` sont configurables, `exp` est aligné sur `LOCAL_JWT_TTL_SECS`.
- Les deux tokens sont publiés (server-side apply) dans deux Secrets du namespace du MCP
  (`POD_NAMESPACE`, downward API). **Le RBAC Kubernetes sur ces Secrets gouverne qui obtient
  quel token** — c'est le mécanisme de distribution et de contrôle d'accès.
- En entrée, le Bearer est validé en ES256 contre la clé publique du certificat
  (`DecodingKey::from_ec_pem` accepte directement le PEM de `tls.crt`).

**Ordre de dispatch dans `require_auth` :** `no_auth` → `static_token` → `local_jwt` → OIDC.
Le mode est exclusif : si `--local-jwt` est actif, il court-circuite la validation OIDC.

**Module :** `src/local_jwt.rs` (mint, lecture/écriture des Secrets, bootstrap de démarrage).
La clé de validation est installée dans `AuthState` au démarrage via `set_local_jwt_cert`.

**Limites assumées :** tokens de **rôle partagés** (pas d'identité ni d'audit par personne),
révocation uniquement par rotation de la clé (effet global), TTL long. La cible long terme
reste le passthrough OIDC Kubernetes (droits propres de l'utilisateur appelant).

Le déploiement (Certificate cert-manager, RBAC, Deployment avec downward API) est fourni par
le packaging du projet, pas dans ce dépôt.

---

## Accès au cluster : lectures via le diagnostic, écritures directes

```
tools de lecture (get_instance_status, list_instances, prérequis de get_package_info)
        │  GET /apis/admin.vynil.solidite.fr/v1/namespaces/{ns}/{kind}/{name}/{item}
        ▼
kube-apiserver ──► vynil-server (API agrégée, lecture seule)
                     • SubjectAccessReview sur le ServiceAccount du MCP (`get` sur vynil.solidite.fr)
                     • anonymisation des secrets (state, children, logs)

tools d'écriture (upsert_instance, delete_instance, force_package_scan) et catalogue
        │  appels directs kube (Api<…>)
        ▼
kube-apiserver
```

Le MCP a été écrit avant le serveur de diagnostic ; il ne ré-implémente plus ce que celui-ci fournit.
`src/vynil/diag.rs` est le client de cette API (chemins, classement des échecs 403 / 404 / 503, décodage
des items `packages`, `state`, `children` et des logs). `VynilClient::diag()` le construit sur le même
client kube : l'identité appelante est le ServiceAccount du MCP, donc le serveur de diagnostic autorise
et anonymise pour cette identité.

| Besoin | Source |
|--------|--------|
| Statut, conditions, options d'une instance | item `state` |
| Logs d'install, du contrôleur, des workloads, enfants en défaut | `agentlog`, `operatorlog`, `childlogs`, `children` |
| Liste des instances (System, Service) et prérequis installés | item `packages` (activable côté serveur ; les `TenantInstance` n'y figurent pas) |
| Catalogue de paquets (`list_packages`, `get_package_info`) | lecture directe des `JukeBox` |
| Écritures et lectures dont elles dépendent | direct : SSA / suppression / annotation des instances, existence d'instance, Job d'install (attente), annotation du `JukeBox`, label du namespace tenant, logs d'un Job de scan |

Les droits RBAC exacts du ServiceAccount sont listés dans le README (section « Accès au cluster »).

---

## Structure des modules

```
src/
├── lib.rs        — AppState, build_app(), build_metrics_app(), spawn_metrics_server()
├── main.rs       — Entrypoint : parse config, init telemetry, démarre les deux serveurs
├── config.rs     — Config (clap + env) avec validate() séparé pour la testabilité
├── auth.rs       — AuthState (JWKS cache + clé locale), Claims, AccessLevel, require_auth
├── local_jwt.rs  — mode JWT auto-signé cert-manager (mint ES256 + publication Secrets)
├── mcp.rs        — JSON-RPC 2.0 : types, dispatch, handle_initialize, handle_tools_list
├── tools/        — un fichier par tool MCP
├── vynil/
│   ├── client.rs — accès Kubernetes direct (catalogue, écritures, attente de Jobs)
│   ├── diag.rs   — client de l'API de diagnostic (lectures d'état d'instance)
│   └── types.rs  — copie locale des CRD Vynil
└── telemetry.rs  — Prometheus recorder + subscriber tracing + OTel OTLP (optionnel)
```

La séparation `lib.rs` / `main.rs` est intentionnelle : elle permet aux tests d'intégration (`tests/`) d'importer `build_app()` et de construire le router sans passer par le `main`.

---

## Observabilité

### Architecture deux-ports

```
Internet / clients MCP
        │
        │  POST /mcp, GET /health, GET /.well-known/…
        ▼
┌─────────────────────┐
│  Port 3000 (public) │  ← build_app()
└─────────────────────┘

Réseau interne (Prometheus, Grafana, …)
        │
        │  GET /metrics
        ▼
┌─────────────────────┐
│  Port 9090 (interne)│  ← build_metrics_app() via spawn_metrics_server()
└─────────────────────┘
```

Le port métriques ne doit **jamais** être exposé publiquement. Protégez-le au niveau réseau (NetworkPolicy Kubernetes, IP allowlist sur le reverse-proxy, ou mTLS inter-service).

### Prometheus

Toujours actif. Un recorder global est installé au démarrage via `telemetry::init_prometheus()` (idempotent, sûr en tests).

Métriques exposées par le template :

| Métrique | Type | Labels | Description |
|----------|------|--------|-------------|
| `http_requests_total` | Counter | `method`, `path`, `status` | Toutes les requêtes HTTP sur le port MCP |
| `http_request_duration_seconds` | Histogram | `method`, `path`, `status` | Durée des requêtes HTTP |
| `mcp_requests_total` | Counter | `method` | Requêtes JSON-RPC MCP par méthode |
| `mcp_auth_errors_total` | Counter | `reason` | Erreurs d'authentification (missing_token, invalid_token, …) |

**À implémenter dans vos forks** : ajoutez des métriques métier avec `metrics::counter!` et `metrics::histogram!` dans vos handlers de tools.

### OpenTelemetry (optionnel)

Activé uniquement si `OTEL_EXPORTER_OTLP_ENDPOINT` (ou `--otel-endpoint`) est défini. Les traces sont exportées via **gRPC/OTLP** (`BatchSpanProcessor` — envoi asynchrone, non-bloquant).

**Comportement en cas d'échec** : si le collector est injoignable au démarrage, un warning est émis sur stderr et le serveur démarre sans export de traces. Les spans sont silencieusement perdus si la file d'attente se remplit.

**Shutdown propre** : `telemetry::shutdown_otel()` est appelé à la fin de `main()` pour flusher les spans en attente avant l'arrêt du processus.

**À implémenter dans vos forks** :

- **Propagation de contexte distribué** : câblez `TraceContextPropagator` et extrayez le header W3C `traceparent` des requêtes MCP entrantes si vous avez besoin de traces end-to-end entre services.
- **Attributs de ressource** : étendez `build_resource()` dans `telemetry.rs` avec `k8s.pod.name`, `deployment.environment`, etc.
- **Export métriques OTLP** : le template n'exporte que des traces. Ajoutez `SdkMeterProvider` + les features OTLP metrics si nécessaire.
- **Auth sur `/metrics`** : le endpoint est public sur son port dédié. Si une authentification applicative est requise, ajoutez un middleware sur `build_metrics_app()`.

---

## Forker ce template

### 1. Renommer le projet

```toml
# Cargo.toml
[package]
name = "vynil-mcp"
```

```rust
// src/main.rs — filtre de log
.unwrap_or_else(|_| "vynil_mcp=info".into())
```

### 2. Ajouter les dépendances métier

```toml
# Cargo.toml [dependencies]
# Exemple : client gRPC pour Hubble
tonic = { version = "0.12", features = ["tls-roots"] }
prost = "0.13"
```

### 3. Créer les modules métier

```
src/
├── <service>/
│   └── client.rs   — client HTTP/gRPC vers le service externe
└── tools/
    ├── mod.rs
    └── <nom_tool>.rs
```

### 4. Enregistrer les tools dans `src/mcp.rs`

```rust
// handle_tools_list : décrire les tools exposés
pub(crate) fn handle_tools_list(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::ok(id, serde_json::json!({
        "tools": [
            {
                "name": "mon_tool",
                "description": "Description du tool",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "param": { "type": "string", "description": "..." }
                    },
                    "required": ["param"]
                }
            }
        ]
    }))
}

// handle dans tools/call :
"tools/call" => {
    let name = req.params["name"].as_str().unwrap_or("");
    match name {
        "mon_tool" => tools::mon_tool::call(req.id, req.params, &state).await,
        _ => JsonRpcResponse::err(req.id, -32601, format!("Unknown tool: {name}")),
    }
}
```

### 5. Utiliser l'`AuthInfo` dans les handlers

```rust
// Dans un handler de tool
use axum::extract::Extension;
use crate::auth::{AuthInfo, AccessLevel};

pub async fn call(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthInfo>,
    // ...
) -> impl IntoResponse {
    if auth.access != AccessLevel::Admin {
        return JsonRpcResponse::err(id, -32603, "Admin access required");
    }
    // ...
}
```

### 6. Adapter les tests

Les tests d'intégration dans `tests/http.rs` utilisent `no_auth_state()` pour les tests fonctionnels. Ajouter des tests spécifiques aux nouveaux tools en suivant le même pattern.

---

## TLS

Le serveur supporte TLS natif via `axum-server` + `rustls`. En production, préférer un reverse proxy (Nginx, Traefik, Caddy) qui gère le TLS — le serveur écoute alors en HTTP derrière le proxy.

Si TLS direct est nécessaire (par exemple pour mTLS) :

```bash
./vynil-mcp \
  --tls-cert /etc/ssl/certs/server.crt \
  --tls-key  /etc/ssl/private/server.key \
  --oidc-issuer ... --oidc-audience ...
```

Les deux flags `--tls-cert` et `--tls-key` doivent être fournis ensemble, sinon le serveur refuse de démarrer.

---

## Docker

L'image utilise un build multi-stage avec [`cargo-chef`](https://github.com/LukeMathWalker/cargo-chef) pour le cache des dépendances et `distroless/cc-debian12` comme image de runtime (pas de shell, surface d'attaque minimale).

```
Stage 1 — chef      : installe cargo-chef
Stage 2 — planner   : génère recipe.json (liste des dépendances)
Stage 3 — builder   : compile les dépendances (cachées), puis le code source
Stage 4 — runtime   : copie le binaire dans distroless
```

La couche des dépendances n'est reconstruite que si `Cargo.toml` ou `Cargo.lock` change.
