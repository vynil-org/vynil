# vynil-mcp

Serveur [MCP](https://modelcontextprotocol.io) (Model Context Protocol) pour [Vynil](https://github.com/vynil-org/vynil), l'opérateur Kubernetes de gestion d'applications.

Permet à un client LLM (Claude, Cursor, etc.) d'interagir avec Vynil sur n'importe quel cluster Kubernetes : lister les instances, inspecter leur état, créer ou modifier des ressources.

## Prérequis

- Un cluster Kubernetes avec Vynil installé
- Un fournisseur OIDC (Authentik, Keycloak, Dex, etc.) pour l'authentification
- Docker ou Rust ≥ 1.82 pour le build local

## Quick start

### Développement local (sans auth)

```bash
cargo run -- --no-auth

# Health check
curl http://localhost:3000/health

# Lister les tools MCP
curl -X POST http://localhost:3000/mcp \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
```

### Production

```bash
cargo run -- \
  --oidc-issuer  https://auth.example.com/application/o/vynil-mcp/ \
  --oidc-audience vynil-mcp-client \
  --public-url   https://vynil-mcp.example.com
```

Ou via variables d'environnement :

```bash
OIDC_ISSUER=https://auth.example.com/application/o/vynil-mcp/ \
OIDC_AUDIENCE=vynil-mcp-client \
MCP_PUBLIC_URL=https://vynil-mcp.example.com \
./vynil-mcp
```

### Docker

```bash
docker build -t vynil-mcp .
docker run -p 3000:3000 -p 9090:9090 \
  -e OIDC_ISSUER=https://auth.example.com/application/o/vynil-mcp/ \
  -e OIDC_AUDIENCE=vynil-mcp-client \
  -e MCP_PUBLIC_URL=https://vynil-mcp.example.com \
  vynil-mcp
```

## Tools

| Tool | Accès | Description |
|------|-------|-------------|
| `list_packages` | Read | Liste tous les packages Vynil disponibles sur le cluster, groupés par type (Tenant, System, Service) |
| `get_package_info` | Read | Détails complets d'un package : options, types, valeurs par défaut, prérequis et recommandations |
| `list_instances` | Read | Liste toutes les instances installées avec leur statut (Ready ou description de l'erreur) |
| `get_instance_status` | Read | Diagnostic complet d'une instance : conditions, version, URLs, logs en cas d'échec |
| `upsert_instance` | Admin | Installe ou met à jour une instance Vynil (crée si elle n'existe pas, met à jour les options sinon) |
| `delete_instance` | Admin | Désinstalle une instance et supprime toutes ses ressources (irréversible) |

## Configuration

| Flag / Env | Défaut | Description |
|------------|--------|-------------|
| `--listen` / `MCP_LISTEN` | `0.0.0.0:3000` | Adresse d'écoute principale |
| `--kubeconfig` / `KUBECONFIG` | in-cluster | Chemin vers le kubeconfig (dev local) |
| `--oidc-issuer` / `OIDC_ISSUER` | — | URL de l'issuer OIDC (obligatoire sans `--no-auth`) |
| `--oidc-audience` / `OIDC_AUDIENCE` | — | Client ID (obligatoire sans `--no-auth`) |
| `--oidc-ca-cert` / `OIDC_CA_CERT` | — | CA privé pour les requêtes JWKS (PEM) |
| `--auth-groups-admin` / `AUTH_GROUPS_ADMIN` | `vynil-admin` | Groupes avec accès complet (virgule) |
| `--auth-groups-read` / `AUTH_GROUPS_READ` | `vynil-read` | Groupes read-only (virgule) |
| `--public-url` / `MCP_PUBLIC_URL` | — | URL publique du serveur (metadata OAuth) |
| `--no-auth` / `NO_AUTH` | `false` | Désactive l'auth — dev local uniquement |
| `--metrics-listen` / `METRICS_LISTEN` | `0.0.0.0:9090` | Adresse d'écoute pour `/metrics` (Prometheus) |
| `--otel-endpoint` / `OTEL_EXPORTER_OTLP_ENDPOINT` | — | Endpoint OTLP gRPC pour les traces |

## Routes

| Méthode | Chemin | Port | Auth | Description |
|---------|--------|------|------|-------------|
| `POST` | `/mcp` | 3000 | Oui | Endpoint JSON-RPC MCP |
| `GET` | `/health` | 3000 | Non | Health check |
| `GET` | `/.well-known/oauth-protected-resource` | 3000 | Non | Découverte OAuth (RFC 9728) |
| `GET` | `/metrics` | 9090 | Non | Métriques Prometheus (port interne) |

> Le endpoint `/metrics` ne doit jamais être exposé publiquement — protégez-le au niveau réseau (NetworkPolicy, IP allowlist).

## Tests

```bash
cargo test
```

## CI

Chaque PR déclenche : `cargo fmt`, `cargo clippy -D warnings`, `cargo test`, `cargo audit`.
