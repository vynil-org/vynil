# Exports inter-packages

Un paquet peut **publier** des fichiers pour d'autres paquets, et un autre paquet peut
les **consommer**. Le fournisseur publie en fin d'installation, dans le `status` de sa
propre instance ; les consommateurs reçoivent les fichiers sur disque, à partir de leur
hook `context_<type>` (voir [Consommer](#consommer-déclaration-et-utilisation)). Rien ne passe par le JukeBox : les fournisseurs
sont résolus exactement comme les services.

## Publier : le répertoire `exports/`

Le paquet fournisseur porte un répertoire `exports/` et déclare sa clé dans
`package.yaml` :

```yaml
exports:
  key: auth
```

`exports.key` est obligatoire dès qu'un répertoire `exports/` existe : l'installation
échoue sans lui. `package build` refuse `exports/` sans `exports.key`, `exports.key`
sans `exports/`, et `exports/` sur un paquet `system` (seuls les paquets `service` et
`tenant` exportent). La clé doit
correspondre à `^[a-z][a-z0-9_-]{0,62}$`. Les clés
réservées sont refusées : les noms des modules Rhai statiques (`core`, `crypto`,
`host`, `http`, `k8s`, `oci`, `password`, `s3`, `semver`), les noms des scripts agent
livrés (`install`, `build`, `template`, `test`, …) et les préfixes de noms de hooks
(`context_`, `install_`, `delete_`, `backup_`, `restore_`, `template_`,
`schedule_backup`, `maintenance_`, `update_`, `init_from`) — le répertoire d'imports
étant sur le chemin du resolver, une clé pourrait sinon usurper un slot de hook.

La clé est aussi la façon dont les consommateurs trouvent le fournisseur : la résolution
parcourt `status.services`, le paquet doit donc publier la clé à l'installation — la clé
passée à `instance.set_services(...)` doit être égale à `exports.key`. Une clé exportée
mais jamais publiée là ne se résout à rien.

### Les quatre formes de fichiers

```text
exports/
├── module.rhai        # module Rhai, publié tel quel
├── module.rhai.hbs    # module Rhai pré-templaté (rendu à la publication)
├── login.hbs          # partial Handlebars, publié tel quel
└── login.hbs.hbs      # partial Handlebars pré-templaté
```

- `<name>` doit correspondre à `^[A-Za-z0-9_-]{1,100}$`.
- Le répertoire est plat : un sous-répertoire est refusé, et deux fichiers donnant le
  même nom publié (`login.hbs` et `login.hbs.hbs`) sont une erreur de doublon.
- Le répertoire ne doit pas être vide.

### Ce qui se passe à l'installation

En fin d'installation réussie d'un paquet service ou tenant, l'agent :

1. rend chaque fichier pré-templaté avec le contexte d'installation — la même carte de
   contexte que les scripts et templates du paquet,
2. compile chaque résultat — Handlebars pour les `.hbs`, syntaxe Rhai (sans évaluation)
   pour `module.rhai`,
3. publie `{key, hash, content}` dans `status.exports` de l'instance (`content` est la
   carte des fichiers, compressée et encodée en base64 ; `hash` est le SHA-256 de son
   JSON).

Bornes de taille : le `content` compressé ne peut pas dépasser 256 Kio, et les fichiers
publiés 4 Mio une fois décompressés — une publication au-delà de l'une ou l'autre borne
fait échouer l'installation. Tout échec — rendu, compilation, écriture du statut — fait
échouer l'installation : les consommateurs gardent la publication précédente. Si le
répertoire `exports/` disparaît du paquet, l'installation suivante vide `status.exports`.
Un paquet qui n'a jamais eu de répertoire `exports/` ne touche jamais son statut.

## Pré-templates et échappement

Le texte publié est réévalué côté consommateur. Deux syntaxes gardent une expression
pour plus tard, dans un fichier pré-templaté :

- `\{{expr}}` écrit le `{{expr}}` littéral dans le fichier publié — évalué plus tard,
  dans le contexte du consommateur.
- `{{{{raw}}}} … {{{{/raw}}}}` écrit son contenu intact.

Les valeurs substituées dans un pré-template (`{{x}}`, appels de helpers) sont
**échappées** pour qu'une valeur du fournisseur ne devienne jamais du code chez le
consommateur :

- Dans `module.rhai`, chaque caractère traité devient une séquence `\xNN` (`\` →
  `\x5C`, `"` → `\x22`, `{` → `\x7B`, `` ` `` → `\x60`, `$` → `\x24`, saut de ligne →
  `\x0A`, CR → `\x0D`). La sortie ne contient jamais de guillemet double : une valeur
  ne peut pas fermer sa chaîne — **à condition de placer la valeur entre guillemets
  doubles**. Une substitution hors chaîne, dans une chaîne brute (`#"…"#`) ou dans un
  commentaire n'est pas protégée. Une chaîne backtick est brute : la valeur y reste
  littérale, sans séquence d'échappement ni interpolation.
- Dans les fichiers `.hbs`, chaque ligne d'une valeur substituée contenant `{`, `\`,
  `"`, `'`, un backtick ou `$` est remplacée en entier par
  `{{vynil_lit "<base64>"}}`, qui rend la ligne à l'octet chez le consommateur.

### Limites de l'échappement automatique

- `{{{x}}}` et `{{&x}}` sont bruts : jamais échappés.
- Les helpers de bloc écrivent directement (`to_json`, `from_json`, `jsonnet`) : non
  échappés.
- Ne substituez jamais une valeur dans un paramètre chaîne d'une expression `\{{…}}`
  (`url="{{x}}"`). Si la valeur contient `{`, `\`, `"`, `'`, `$` ou un backtick, elle est
  remplacée par un appel `{{vynil_lit "…"}}` dont les guillemets ferment votre chaîne :
  le consommateur reçoit silencieusement une valeur tronquée telle que `{{vynil_lit ` —
  aucune erreur n'est levée.
- N'écrivez jamais de `\` littéral juste avant une substitution — partials du paquet
  compris. Deux antislashs devant `{{` font que `package build` refuse la source ; les
  partials du paquet ne sont pas vérifiés, la règle donc repose sur l'auteur. Utilisez
  `\x5C` pour un antislash dans une chaîne Rhai.
- Une valeur multiligne insérée dans un manifeste YAML peut y ajouter des clés :
  quotez-la.

## Consommer : déclaration et usage

Le consommateur déclare les services qu'il consomme, dans `requirements` ou
`recommandations` :

```yaml
requirements:
  - system_service: auth    # ou tenant_service: auth
```

La clé déclarée est le nom de l'export. Déclarez aussi un `vynil_version` minimal —
`"0.9.0"`, la version qui livre les exports : un agent antérieur ignore les exports et
ne dépose aucun import — les scripts échoueraient sur `import "auth"`.

Les imports sont en place à partir du hook `context_<type>` (`context_tenant`,
`context_service`, `context_system`) et pour les templates — **pas dans
`context_pre`**, qui précède. L'agent :

1. liste les `ServiceInstance` du cluster — plus les `TenantInstance` des namespaces du
   tenant, pour un paquet tenant,
2. résout le fournisseur de chaque clé déclarée : la première instance portant la clé
   est le fournisseur — aucun repli si ses `status.exports` ne correspondent pas à la
   clé ; un service lié à un tenant est
   écarté sauf si le consommateur est un paquet tenant de ce même tenant ; et —
   pour un paquet tenant — une clé déclarée dans les deux scopes est résolue d'abord
   côté tenant,
3. écrit les fichiers du fournisseur dans le répertoire d'imports : `module.rhai`
   devient `<imports>/<clé>.rhai`, les partials `<imports>/<clé>/<nom>.hbs`.

C'est cette étape d'imports qui est sautée pour un paquet qui ne déclare ni
`system_service` ni `tenant_service` : aucune instance n'est listée pour les exports,
aucun import n'est écrit.

Puis utilisez les imports :

```rhai
import "auth" as auth_lib;   // le répertoire d'imports est sur le chemin du resolver
```

```yaml
# n'importe quel *.yaml.hbs du paquet
annotation: "{{> auth/sso}}"
```

- Un fournisseur absent n'est pas une erreur : rien n'est écrit, exactement comme un
  service absent. L'installation continue ; un script ou un template qui a besoin de
  l'export échoue de lui-même.
- Un export fournisseur corrompu est traité comme absent : un warning, et les imports
  précédents de cette clé sont retirés.
- Seuls les imports écrits par l'agent sont retirés (ils portent un fichier témoin) ;
  des imports posés à la main ne sont jamais retirés.
- Les imports ne sont **pas disponibles dans les hooks backup et restore** (limite de
  la v1) : ces jobs ne chargent pas les exports.

## Rejeu quand un fournisseur change

L'opérateur résout les fournisseurs avec la même fonction que l'agent et injecte le hash
combiné des exports consommés dans le Job du consommateur, en variable d'environnement
`EXPORTS_HASH`. Quand les exports d'un fournisseur changent, ce champ change et le Job
du consommateur est recréé : le consommateur est rejoué. Un paquet qui ne consomme
rien garde un Job inchangé.

Les fournisseurs ne sont pas surveillés : le changement atteint le consommateur à sa
prochaine réconciliation — le consommateur est donc rejoué à son passage suivant, au
plus 15 minutes après le changement du fournisseur (l'opérateur requeue chaque
consommateur toutes les 15 minutes).

Si l'agent ne peut pas lister les instances pendant l'installation du
consommateur, le Job échoue : rien n'est installé à partir d'une liste partielle, où
une clé fournie dans les deux portées se résoudrait vers le mauvais fournisseur. Une
fois ses essais épuisés, le Job en échec ne repart pas de lui-même : posez l'annotation
`vynil.solidite.fr/force-reinstall` sur l'instance consommatrice. Le même listage a
lieu à la reconfiguration et à la suppression, qui échouent aussi tant qu'il ne
réussit pas.

## Hors cluster : `VYNIL_IMPORTS_DIR`

Le répertoire d'imports est `/tmp/vynil-imports` par défaut ; la variable
d'environnement `VYNIL_IMPORTS_DIR` le remplace. Pour `agent package test` et
`agent package lint`, hors cluster, déposez-y les imports des fournisseurs (sous
`<clé>.rhai` et `<clé>/<nom>.hbs`) pour que `import "<clé>"` et `{{> <clé>/<nom>}}` se
résolvent.

## Avertissements

- `status.exports` est lisible par qui peut lire l'instance : **ne mettez jamais de
  secret dans un export**.
- Un rendu non déterministe dans un pré-template (`gen_password`, une date) change le
  hash publié à chaque réinstallation du fournisseur — et rejoue tous ses consommateurs.

## Sécurité

Un export est du code non fiable : il arrive via `status.exports` d'une autre instance
et s'exécute chez l'agent, qui détient `cluster-admin`. Les exports inter-packages sont
donc confinés.

### Le module importé s'exécute dans un moteur confiné

`import "<clé>"` n'exécute pas le module du fournisseur dans le moteur de votre script :
le module est compilé et évalué dans un moteur séparé, et seul son relais
rejoint votre script. Le moteur confiné ne fournit que :

- les registraires `core`, crypto (hashes), `semver` et `password` de `vynil-core`, et
  le module statique `core`.

Il ne fournit ni le groupe `host::` (environnement, fichiers, shell : `get_env`,
`file_read`, `shell_run`, …), ni `http`, `k8s`, `s3` ou `oci`, ni les surfaces
d'instance, ni `handlebars`, et ne résout aucun `import` : un module qui importe un
autre module échoue. `sleep` et `gen_private_key` (durée non bornée) n'y sont pas
utilisables non plus, ni en global ni par `core::` : l'appel lève.

Seules des données franchissent le relais, dans les deux sens : unit, booléen, entier,
flottant, caractère, chaîne, blob, et tableaux et cartes de ces types, récursivement.
Une fonction ou une closure ne franchit jamais le relais — la rendre, la lever ou la
passer en argument est une erreur. Toute erreur levée par le module atteint votre
script comme une erreur dont la valeur est une chaîne (`E_EXPORTS_SANDBOX: …`) ; une
valeur levée par `throw` ne franchit jamais le relais telle quelle. Le moteur borne
les tailles et la profondeur : 1 000 000 d'opérations, 64 niveaux d'appel, des chaînes
de 1 Mio, 10 000 entrées de tableau et de carte — au-delà, c'est une erreur.

Le confinement protège les droits (hôte, cluster, réseau, secrets), pas la
disponibilité : ni le temps d'exécution ni la pile ne sont bornés, un module exporté
peut encore faire échouer le Job du consommateur (débordement de pile par récursion
ou imbrication démesurée, calcul long dans un appel natif).

### Les partials ne calculent que

Un partial publié n'invoque que les helpers d'une liste d'autorisation : les built-ins
et extras de Handlebars, les helpers de chaîne, JSON, regex, UUID, encodage, crypto et
mot de passe — sauf `gen_private_key`, refusé dans les partials lui aussi car sa durée
n'est pas bornée — et les helpers de contexte Vynil. Une invocation doit nommer
littéralement son helper : une tête qui est un chemin ou une sous-expression est
refusée, avec ou sans paramètres. Une sous-expression employée comme argument ou valeur
de hash est aussi une invocation : son helper doit figurer dans la liste, même sans
paramètre. Le nom d'un partial est toujours littéral — un nom calculé
(`{{> (lookup this "n")}}`) est refusé, car le résultat d'un helper y deviendrait un
nom recopié dans le message d'erreur du rendu. `pack` refuse un partial qui nomme un
helper hors liste (`E_EXPORTS_HELPER`) : le fournisseur l'apprend à l'installation ;
`write_imports` refait ce contrôle sur chaque partial décodé, car un `status` peut
avoir été écrit sans passer par `pack`. Les helpers de l'hôte (`env_var`,
`render_file`, `render_template`, `jsonnet`) sont refusés en toute position : bloc,
bloc brut, sous-expression, `else`, paramètre de hash, bloc de partial, `*inline`.

### Écrire un status revient à fournir du code

`status.exports` porte du code que l'agent exécute : l'écrire, c'est remettre à l'agent
du code à exécuter sous `cluster-admin`. Le droit `update` sur `tenantinstances/status`
a été retiré du rôle agrégé à `admin` : aucun rôle destiné à un utilisateur n'écrit un
status. **Les clusters existants doivent mettre à jour le paquet `vynil`** pour obtenir
ce changement de RBAC.

## Exemple complet

Paquet fournisseur (`type: service`) :

```text
auth-service/
├── package.yaml
├── exports/
│   ├── module.rhai
│   └── sso.hbs
├── scripts/
│   └── install_post.rhai
└── tests/
    └── default.yaml
```

`package.yaml` :

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Package
metadata:
  name: auth-service
  category: security
  type: service
  description: Publishes the SSO helpers.
  features: []
requirements: []
exports:
  key: auth
```

`exports/module.rhai` :

```rhai
fn login_url(base) {
    "https://sso." + base + "/login"
}
```

`exports/sso.hbs` :

```text
sso
```

`scripts/install_post.rhai` — le fournisseur publie la clé de service que les
consommateurs déclarent (registre de capacités, `status.services`) ; la clé passée à
`set_services` doit être égale à `exports.key`, sinon aucun consommateur ne résout ce
fournisseur :

```rhai
fn run(instance, context) {
    instance.set_services([#{ key: "auth" }]);
    context
}
```

`tests/default.yaml` — aucun assert : le test déroule l'installation entière,
`install_post` compris :

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Test
metadata:
  name: default
  description: Installs auth-service; install_post publishes the auth key.
instance:
  name: auth-service
  namespace: mytest-apps
```

Paquet consommateur :

```text
web-app/
├── package.yaml
├── others/
│   └── svc.yaml.hbs
├── scripts/
│   └── install_post.rhai
└── tests/
    └── default.yaml
```

`package.yaml` :

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Package
metadata:
  name: web-app
  category: apps
  type: service
  description: Consumes the auth exports.
  features: []
requirements:
  - system_service: auth
  - vynil_version: "0.9.0"
```

`scripts/install_post.rhai` :

```rhai
import "auth" as auth_lib;   // résolu depuis le répertoire d'imports

fn run(_instance, context) {
    let url = auth_lib::login_url("example.com");
    host::log_info("SSO endpoint: " + url);
    context
}
```

`others/svc.yaml.hbs` — le partial n'est pas quoté : le fichier publié se termine par un
saut de ligne, et un saut de ligne replié dans des guillemets YAML rendrait `sso ` avec
un espace de fin :

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: web-app
  annotations:
    vynil.solidite.fr/sso: {{> auth/sso}}
data:
  mode: production
```

`tests/default.yaml` :

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Test
metadata:
  name: default
  description: Installs web-app with the auth exports present.
instance:
  name: web-app
  namespace: mytest-apps
asserts:
  - name: ConfigMap exists
    selector:
      kind: ConfigMap
      name: web-app
    matcher:
      exact: 1
```

Hors cluster, déposez les imports du fournisseur dans `$VYNIL_IMPORTS_DIR` (`auth.rhai`
et `auth/sso.hbs`, tels que l'agent les écrit depuis la publication du fournisseur), puis
exécutez `agent package lint -p ./web-app` et `agent package test -p ./web-app --all`.