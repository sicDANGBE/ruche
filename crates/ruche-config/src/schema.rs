//! Description de chaque type d'objet et de chaque champ.
//!
//! Source unique : la validation y prend les champs permis, `ruche explain`
//! et docs/reference-objets.md en sont tirés. Un champ ajouté ici sans être
//! lu, ou lu sans être ici, fait échouer un test.
//!
//! Les textes sont en Markdown simple : `code`, **gras** et [liens](…).

use crate::Kind;

/// Un type d'objet.
#[derive(Debug)]
pub struct Resource {
    /// Type.
    pub kind: Kind,
    /// Rôle, en une ligne.
    pub summary: &'static str,
    /// Namespace où il s'écrit.
    pub place: &'static str,
    /// Noms des objets de Kubernetes qui jouent ce rôle.
    pub kube: &'static [&'static str],
    /// Ce qu'il faut savoir avant de l'écrire.
    pub notes: &'static [&'static str],
    /// Fichier complet et valide.
    pub example: &'static str,
    /// Champs propres à ce type, après [`COMMON`].
    pub fields: &'static [Field],
}

/// Un champ, ou une section qui en contient d'autres.
#[derive(Debug)]
pub struct Field {
    /// Nom TOML ; entre `<` et `>` si c'est l'auteur du fichier qui le choisit.
    pub name: &'static str,
    /// Forme de la valeur.
    pub ty: Type,
    /// Obligatoire, ou ce qui vaut sans lui.
    pub need: Need,
    /// Valeur d'exemple, en TOML. Vide pour une section.
    pub example: &'static str,
    /// Rôle, en un paragraphe.
    pub help: &'static str,
    /// Valeurs permises et leur sens, s'il n'y en a que quelques-unes.
    pub values: &'static [(&'static str, &'static str)],
    /// Précisions, un paragraphe chacune.
    pub notes: &'static [&'static str],
    /// Champs d'une section.
    pub fields: &'static [Field],
}

/// Un champ est-il à écrire ?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Toujours.
    Required,
    /// Non : cette valeur s'applique, en TOML.
    Default(&'static str),
    /// Non, et rien ne le remplace.
    Optional,
    /// Selon les autres champs.
    Depends(&'static str),
}

/// Forme d'une valeur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Type {
    Text,
    Int,
    Bool,
    Name,
    Namespace,
    Cpu,
    Size,
    Duration,
    Port,
    Image,
    Choice,
    ChoiceList,
    TextList,
    PortList,
    NameList,
    Command,
    EnvValue,
    TmpfsList,
    Table,
}

impl Type {
    /// Types dont l'écriture demande une explication.
    pub const EXPLAINED: [Type; 9] = [
        Type::Name,
        Type::Namespace,
        Type::Cpu,
        Type::Size,
        Type::Duration,
        Type::Port,
        Type::Image,
        Type::Command,
        Type::EnvValue,
    ];

    /// Nom court.
    pub fn label(self) -> &'static str {
        match self {
            Type::Text => "texte",
            Type::Int => "entier",
            Type::Bool => "`true` ou `false`",
            Type::Name => "nom",
            Type::Namespace => "namespace",
            Type::Cpu => "CPU",
            Type::Size => "taille",
            Type::Duration => "durée",
            Type::Port => "port",
            Type::Image => "image",
            Type::Choice => "choix",
            Type::ChoiceList => "liste de choix",
            Type::TextList => "liste de textes",
            Type::PortList => "liste de ports",
            Type::NameList => "liste de noms",
            Type::Command => "commande",
            Type::EnvValue => "texte ou secret",
            Type::TmpfsList => "liste de dossiers",
            Type::Table => "section",
        }
    }

    /// Comment l'écrire ; vide si le nom suffit.
    pub fn syntax(self) -> &'static str {
        match self {
            Type::Name => {
                "1 à 32 caractères parmi `a-z`, `0-9` et `-`, sans tiret au début ni à la fin"
            }
            Type::Namespace => {
                "`plateforme` (la racine), `equipe` ou `equipe/projet` ; pas de niveau en plus"
            }
            Type::Cpu => "`\"2\"` cœurs ou `\"500m\"` (millièmes) ; pas de virgule",
            Type::Size => {
                "entre guillemets, un entier suivi de `Ki`, `Mi`, `Gi` ou `Ti` ; sans unité, des octets"
            }
            Type::Duration => "entre guillemets, un entier suivi de `ms`, `s`, `m` ou `h`",
            Type::Port => "entier de 1 à 65535, sans guillemets",
            Type::Image => {
                "`registre/dépôt@sha256:…`. Une étiquette (`:latest`) est refusée. Écrivez `docker.io/library/nginx`, pas `nginx` : Ruche n'ajoute pas `library/`."
            }
            Type::Command => {
                "liste de textes, le programme en premier, sans shell : ni `$VAR`, ni `|`. N'y mettez pas de secret : elle se lit dans la configuration et dans la liste des processus."
            }
            Type::EnvValue => {
                "`\"texte\"`, avec les guillemets même pour un nombre, ou `{ secret = \"nom\" }`"
            }
            _ => "",
        }
    }
}

const fn field(
    name: &'static str,
    ty: Type,
    need: Need,
    example: &'static str,
    help: &'static str,
) -> Field {
    Field {
        name,
        ty,
        need,
        example,
        help,
        values: &[],
        notes: &[],
        fields: &[],
    }
}

const fn section(
    name: &'static str,
    need: Need,
    help: &'static str,
    fields: &'static [Field],
) -> Field {
    Field {
        fields,
        ..field(name, Type::Table, need, "", help)
    }
}

impl Field {
    const fn values(self, values: &'static [(&'static str, &'static str)]) -> Field {
        Field { values, ..self }
    }

    const fn notes(self, notes: &'static [&'static str]) -> Field {
        Field { notes, ..self }
    }

    const fn fields(self, fields: &'static [Field]) -> Field {
        Field { fields, ..self }
    }

    /// Le nom est-il choisi par l'auteur du fichier (`[volumes.<nom>]`) ?
    pub fn is_free(&self) -> bool {
        self.name.starts_with('<')
    }
}

use Need::{Default as Or, Depends, Optional, Required};

/// Champs de tous les objets.
pub const COMMON: &[Field] = &[
    field(
        "api",
        Type::Text,
        Required,
        "\"ruche/v1\"",
        "version du format de fichier",
    ),
    field(
        "kind",
        Type::Text,
        Required,
        "\"service\"",
        "type d'objet, parmi ceux que liste `ruche explain`",
    ),
    field(
        "name",
        Type::Name,
        Required,
        "\"web\"",
        "nom, unique pour ce type dans son namespace",
    ),
    field(
        "namespace",
        Type::Namespace,
        Required,
        "\"maison/site\"",
        "où vit l'objet. Il doit déjà exister.",
    ),
];

pub(crate) const NAMESPACE: &[Field] = &[
    field(
        "registres",
        Type::TextList,
        Optional,
        "[\"docker.io\", \"ghcr.io\"]",
        "registres d'où les images peuvent venir. **Sans cette liste, aucune image n'entre.**",
    ),
    field(
        "domaines",
        Type::TextList,
        Optional,
        "[\"example.org\"]",
        "noms que les `porte` peuvent exposer. `example.org` couvre aussi ses sous-domaines ; `*.example.org` ne couvre qu'eux.",
    ),
    field(
        "ports_tcp",
        Type::Int,
        Or("0"),
        "2",
        "nombre de ports dédiés permis aux `porte` de type `tls`, 290 au plus",
    ),
    section(
        "images",
        Optional,
        "Exigence envers les images. Sans cette section, une équipe neuve est au niveau `durci`, et un projet suit son équipe.",
        NAMESPACE_IMAGES,
    ),
    section(
        "trace",
        Optional,
        "Copie des traces de débogage vers un stockage S3, pour ce namespace et ses projets : [guide de débogage](guide-debogage.md).",
        NAMESPACE_TRACE,
    ),
    section(
        "quota",
        Optional,
        "Enveloppe de l'équipe et de tous ses projets. Au-delà, un envoi est refusé, ou les services ralentissent (`cpu`, `debit_disque`) ; Ruche n'arrête rien pour un quota, mais un service trop ralenti peut échouer à sa sonde et être relancé.",
        NAMESPACE_QUOTA,
    ),
];

pub(crate) const NAMESPACE_QUOTA: &[Field] = &[
    field(
        "cpu",
        Type::Cpu,
        Optional,
        "\"4\"",
        "cœurs que ses services se partagent, sur chaque machine. Rien n'est refusé : au-delà, ils ralentissent. Quand la machine est pleine, chaque équipe reçoit selon ce nombre.",
    ),
    field(
        "memory",
        Type::Size,
        Optional,
        "\"8Gi\"",
        "total de la mémoire déclarée, avec les copies, les conteneurs ajoutés et les tâches. Un service arrêté ne compte pas.",
    ),
    field(
        "disque",
        Type::Size,
        Optional,
        "\"100Gi\"",
        "total des volumes : leur `size`, qui devient obligatoire, et ceux qu'un service supprimé a laissés. Un service arrêté compte.",
    ),
    field(
        "debit_disque",
        Type::Size,
        Optional,
        "\"50Mi\"",
        "octets lus, et autant d'écrits, par seconde sur chaque machine. Au-delà, ses services attendent. Dans une équipe seulement.",
    ),
    field(
        "projets",
        Type::Int,
        Optional,
        "10",
        "nombre de projets de l'équipe, de 1 à 255. Dans une équipe seulement.",
    ),
];

pub(crate) const NAMESPACE_IMAGES: &[Field] = &[field(
    "niveau",
    Type::Choice,
    Required,
    "\"durci\"",
    "contrôle fait sur chaque image : [guide des images](guide-images.md)",
)
.values(&[
    (
        "\"durci\"",
        "refuse les images non conformes au profil Ruche",
    ),
    (
        "\"compat\"",
        "accepte toute image épinglée d'un registre permis",
    ),
])];

pub(crate) const NAMESPACE_TRACE: &[Field] = &[
    field(
        "url",
        Type::Text,
        Required,
        "\"https://s3.eu-west-3.amazonaws.com/mon-seau/ruche\"",
        "adresse du seau, `https://hôte/seau`, avec un préfixe si besoin",
    ),
    field(
        "region",
        Type::Text,
        Required,
        "\"eu-west-3\"",
        "région du stockage",
    ),
    field(
        "identifiant",
        Type::Text,
        Required,
        "\"AKIAEXEMPLE\"",
        "identifiant de la clé d'accès",
    ),
    field(
        "secret",
        Type::Name,
        Required,
        "\"s3-trace\"",
        "`secret` du même namespace qui contient la clé d'accès",
    ),
    field(
        "retention_jours",
        Type::Int,
        Or("365"),
        "90",
        "jours pendant lesquels rien ne peut être effacé, de 1 à 3650",
    ),
];

pub(crate) const SERVICE: &[Field] = &[
    field(
        "node",
        Type::Name,
        Optional,
        "\"pc\"",
        "machine du cluster où tourne le service, parmi celles que montre `ruche node`. Sans lui, Ruche choisit celle qui a le plus de place, et en change si elle ne répond plus. Un service avec des volumes, une section `[sauvegarde]` ou `type = \"stateful\"`, lui, va sur le maître choisi et n'en bouge jamais seul : [guide du cluster](guide-cluster.md).",
    ),
    field(
        "ailleurs",
        Type::Bool,
        Or("false"),
        "true",
        "avec `node` : le service peut tourner sur une autre machine quand la sienne ne répond plus, ou n'a pas la place quand il est déclaré ; il y revient ensuite. Refusé avec des volumes, `[sauvegarde]` ou `type = \"stateful\"`.",
    ),
    field(
        "copies",
        Type::Int,
        Or("1"),
        "2",
        "instances en marche ensemble, de 1 à 20. Les visites se partagent entre elles, et une mise à jour les remplace une par une. À laisser à 1 pour une application qui garde des sessions en mémoire ou lance ses propres tâches ; toujours 1 avec un volume.",
    ),
    field(
        "ports",
        Type::PortList,
        Optional,
        "[8080]",
        "ports où l'application écoute. Une `porte` ne peut viser qu'un port de cette liste, et un service d'une autre machine ou d'un autre projet n'en joint pas d'autre.",
    ),
    field(
        "type",
        Type::Choice,
        Optional,
        "\"stateful\"",
        "le service a-t-il des données à garder ? Sans ce champ, un service avec un volume à garder est `stateful`, les autres `stateless`",
    )
    .values(&[
        (
            "\"stateless\"",
            "rien à garder ; refusé avec un volume qui n'est pas `ephemere`, ou avec `[sauvegarde]`",
        ),
        ("\"stateful\"", "des données à garder"),
    ]),
    field(
        "command",
        Type::Command,
        Optional,
        "[\"/bin/app\", \"--port\", \"8080\"]",
        "programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image. Son `CMD` est alors ignoré, comme dans Kubernetes. Sans lui, l'image décide. Le changer relance l'instance.",
    ),
    field(
        "args",
        Type::Command,
        Optional,
        "[\"postgres\", \"-c\", \"shared_buffers=256MB\"]",
        "remplace le `CMD` de l'image. Sans lui, l'image décide. Le changer relance l'instance.",
    ),
    field(
        "export",
        Type::Bool,
        Or("false"),
        "true",
        "service placé dans une équipe : le rend joignable depuis ses projets, sous le nom `<service>.<equipe>.ruche.internal`",
    ),
    field(
        "trace",
        Type::Choice,
        Or("\"refuse\""),
        "\"autorise\"",
        "traçage de l'instance réelle : [guide de débogage](guide-debogage.md)",
    )
    .values(&[
        ("\"refuse\"", "personne ne peut tracer ce service"),
        ("\"autorise\"", "permet `ruche debug --tracer`, avec le droit `debug-tracer`"),
    ]),
    field(
        "env_de",
        Type::NameList,
        Optional,
        "[\"reglages\"]",
        "objets `config` du même namespace dont les `[valeurs]` deviennent des variables. Si deux donnent la même, la dernière l'emporte ; `[env]` l'emporte sur toutes.",
    ),
    field(
        "tmpfs",
        Type::TmpfsList,
        Optional,
        "[\"/var/cache/app\", { path = \"/tmp\", size = \"128Mi\" }]",
        "dossiers en mémoire où l'application peut écrire. Ce qui y est écrit compte dans `memory` et disparaît avec l'instance.",
    )
    .fields(SERVICE_TMPFS),
    section(
        "image",
        Required,
        "L'image à lancer. Une image corrigée par `ruche harden` s'appelle `local/<nom>@sha256:…`.",
        SERVICE_IMAGE,
    ),
    section(
        "resources",
        Required,
        "Ce que l'application peut consommer. Ce sont des plafonds, pas des réservations.",
        SERVICE_RESOURCES,
    ),
    section(
        "probe",
        Required,
        "Comment savoir si l'application répond. Tant que la sonde échoue, la `porte` n'envoie personne vers le service.",
        SERVICE_PROBE,
    )
    .notes(&[
        "Écrivez `http`, `tcp` ou `exec`, un seul des trois.",
        "Une commande `exec` a les droits, les limites et les fichiers de l'application, secrets compris, et les textes de `[env]`. Elle ne reçoit pas les secrets placés dans `[env]`. Au bout de `timeout`, elle est tuée et compte comme un échec. Si elle ne peut pas être lancée, `ruche logs` dit pourquoi.",
        "Une instance qui ne répond plus n'est pas relancée aussitôt : Ruche ne lui envoie plus personne, et les visiteurs reviennent dès qu'elle répond. Une base en panne deux minutes ne fait donc relancer aucun de ses clients.",
    ]),
    section(
        "demarrage",
        Optional,
        "Comment savoir si l'application est prête, au lancement. Essayée chaque seconde, elle laisse ensuite la place à `[probe]`. Sans cette section, `[probe]` sert aussi au démarrage.",
        SERVICE_DEMARRAGE,
    )
    .notes(&[
        "Utile quand démarrer prend plus de temps que répondre, ou se vérifie autrement : fin d'une migration, cache rempli.",
    ]),
    section(
        "env",
        Optional,
        "Variables d'environnement de l'application.",
        SERVICE_ENV,
    ),
    section(
        "secrets",
        Optional,
        "Secrets remis à l'application sous forme de fichiers. C'est la voie conseillée, avec les variables en `_FILE` que beaucoup d'images acceptent.",
        SERVICE_SECRETS,
    ),
    section(
        "configs",
        Optional,
        "Fichiers de réglages, pris dans des objets `config` du même namespace.",
        SERVICE_CONFIGS,
    )
    .notes(&[
        "Les fichiers s'ajoutent à ceux que l'image a déjà dans ce dossier, et remplacent ceux du même nom. L'application les lit sans pouvoir les modifier.",
        "Changer une `config` remplace l'instance, comme changer le service. Si la nouvelle échoue à sa sonde, l'ancienne version revient, avec ses anciens réglages.",
    ]),
    section(
        "volumes",
        Optional,
        "Dossiers dont le contenu est gardé.",
        &[section("<nom>", Optional, "Un volume, sous le nom de votre choix.", SERVICE_VOLUME)],
    )
    .notes(&[
        "Un volume appartient à son service, il ne se partage pas. Il est chiffré et reste sur le disque quand le service est supprimé.",
        "Au-delà de `size`, l'écriture échoue dans l'application (« Disk quota exceeded »), et les autres services gardent leur place. Donnez de la marge à une base de données : PostgreSQL s'arrête quand il ne peut plus écrire. `ruche status` prévient dès 90 %.",
        "Changer `size` relance l'instance. `size` limite aussi le nombre de fichiers et de dossiers : un par tranche de 16 Kio, 1024 au moins.",
        "Un volume qui dépasse déjà la taille demandée reste **sans plafond**, pour ne pas bloquer l'application. `ruche status` le signale : augmentez `size`, ou libérez de la place puis lancez `ruche restart`.",
        "Il faut un disque avec quotas. Sinon `ruche status` affiche « taille non imposée » : [les activer](guide-installation.md#limiter-la-taille-des-volumes).",
    ]),
    section(
        "sauvegarde",
        Optional,
        "Ce que Ruche copie de ce service, et sur quels disques.",
        SERVICE_SAUVEGARDE,
    )
    .notes(&[
        "Seul un administrateur de la plateforme ajoute, change ou retire cette section. Les autres renvoient le service avec la section telle quelle.",
        "Sans `export`, il faut au moins un volume gardé. Sans `export` ni `dossiers`, tous les volumes gardés sont copiés, pendant que le service tourne. Une base de données demande `export`, ou `arret = true` : ses fichiers copiés en marche sont inutilisables.",
        "`export` ne va ni avec `dossiers`, ni avec `exclure`, ni avec `arret = true`, ni avec `demarrer_apres`.",
        "`demarrer_apres` est pour une application qui supporte des fichiers absents, comme des vidéos ; jamais pour une base de données. Ses dossiers doivent être copiés : dans `dossiers` s'il est écrit, et hors d'`exclure`. [Ce qui se passe pendant ce temps](guide-sauvegarde.md#repartir-avant-la-fin).",
    ]),
    section(
        "containers",
        Optional,
        "Conteneurs ajoutés à côté du principal, 5 au plus. Ils tournent sur la même machine, et chacun joint les autres par `localhost`. Ils servent à ce qui ne vit pas séparément : un cache local, un envoi de journaux. Une application et sa base restent deux services.",
        &[section("<nom>", Optional, "Un conteneur ajouté, sous le nom de votre choix.", SERVICE_CONTAINER)],
    )
    .notes(&[
        "Les conteneurs ajoutés démarrent avant le principal et s'arrêtent après lui. L'un d'eux tombe : il est relancé seul. Le changer remplace l'instance entière.",
        "Chacun garde son image, ses limites, sa racine en lecture seule et ses secrets. Il ne voit un volume du service que s'il le demande. Leur mémoire s'ajoute à celle du service.",
        "Les `porte`, les sondes et `ruche debug` ne s'adressent qu'au conteneur principal. `ruche logs` les montre tous.",
    ]),
    section(
        "load",
        Optional,
        "La commande qui reçoit, sur son entrée standard, ce qu'envoie `ruche load <service>`.",
        SERVICE_LOAD,
    )
    .notes(&[
        "Elle est lancée dans l'instance prête, comme une sonde `exec`. Elle est écrite ici, et non choisie à l'envoi : personne ne peut lancer autre chose dans le service. Ajouter ou changer `[load]` ne relance pas l'instance. Exemple complet : [recharger une base](guide-depuis-kubernetes.md#recharger-une-base).",
        "`ruche load` demande le droit de modifier le service. L'audit garde qui, quand, la commande, la taille et l'empreinte SHA-256 de l'envoi, jamais son contenu. Ruche n'en garde aucune copie. Une interruption tue la commande.",
    ]),
];

pub(crate) const SERVICE_TMPFS: &[Field] = &[
    field(
        "path",
        Type::Text,
        Required,
        "\"/var/cache/app\"",
        "chemin absolu dans le conteneur. Écrit seul, sans `size`, il n'a pas besoin des accolades.",
    ),
    field(
        "size",
        Type::Size,
        Or("\"64Mi\""),
        "\"128Mi\"",
        "taille maximale, au plus la mémoire du service",
    ),
];

pub(crate) const SERVICE_IMAGE: &[Field] = &[
    field(
        "ref",
        Type::Image,
        Required,
        "\"docker.io/library/nginx@sha256:0000000000000000000000000000000000000000000000000000000000000000\"",
        "image et son empreinte, d'un des `registres` du namespace",
    ),
    field(
        "exceptions",
        Type::TextList,
        Optional,
        "[\"P10:/chemin/exact\"]",
        "défauts d'image acceptés, un par un. Règles et codes : [guide des images](guide-images.md)",
    ),
];

pub(crate) const SERVICE_RESOURCES: &[Field] = &[
    field(
        "cpu",
        Type::Cpu,
        Required,
        "\"500m\"",
        "temps de processeur au plus",
    ),
    field(
        "memory",
        Type::Size,
        Required,
        "\"256Mi\"",
        "mémoire au plus. Une application qui la dépasse est arrêtée puis relancée.",
    ),
];

pub(crate) const SERVICE_PROBE: &[Field] = &[
    field(
        "http",
        Type::Text,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "\"/healthz\"",
        "page qui doit répondre un code 200 à 399. Ruche l'appelle en HTTP/1.0 avec `Host: <adresse>:<port>` : une application qui filtre les noms d'hôte doit l'accepter.",
    ),
    field(
        "tcp",
        Type::Bool,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "true",
        "la connexion au port doit s'ouvrir",
    ),
    field(
        "exec",
        Type::Command,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "[\"pg_isready\", \"-U\", \"postgres\"]",
        "commande lancée dans l'instance, qui doit sortir avec le code 0",
    ),
    field(
        "port",
        Type::Port,
        Depends("obligatoire avec `http` et `tcp`"),
        "8080",
        "port interrogé",
    ),
    field(
        "interval",
        Type::Duration,
        Or("\"10s\""),
        "\"30s\"",
        "entre deux essais",
    ),
    field(
        "timeout",
        Type::Duration,
        Or("\"2s\""),
        "\"5s\"",
        "attente d'une réponse",
    ),
    field(
        "failures",
        Type::Int,
        Or("3"),
        "5",
        "échecs de suite avant de ne plus envoyer personne à l'instance, 100 au plus",
    ),
    field(
        "relance_apres",
        Type::Duration,
        Or("\"5m\""),
        "\"30s\"",
        "temps sans réponse, une fois les visiteurs écartés, avant de relancer l'instance. `\"0s\"` : tout de suite.",
    ),
    field(
        "start_period",
        Type::Duration,
        Or("\"60s\""),
        "\"5m\"",
        "temps laissé au démarrage. Allongez-le pour une base qui s'initialise. Sans effet avec `[demarrage]`.",
    ),
];

pub(crate) const SERVICE_DEMARRAGE: &[Field] = &[
    field(
        "http",
        Type::Text,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "\"/healthz\"",
        "page qui doit répondre un code 200 à 399. Ruche l'appelle en HTTP/1.0 avec `Host: <adresse>:<port>` : une application qui filtre les noms d'hôte doit l'accepter.",
    ),
    field(
        "tcp",
        Type::Bool,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "true",
        "la connexion au port doit s'ouvrir",
    ),
    field(
        "exec",
        Type::Command,
        Depends("un seul parmi `http`, `tcp` et `exec`"),
        "[\"pg_isready\", \"-U\", \"postgres\"]",
        "commande lancée dans l'instance, qui doit sortir avec le code 0",
    ),
    field(
        "port",
        Type::Port,
        Depends("obligatoire avec `http` et `tcp`"),
        "8080",
        "port interrogé",
    ),
    field(
        "timeout",
        Type::Duration,
        Or("\"2s\""),
        "\"5s\"",
        "attente d'une réponse",
    ),
    field(
        "max",
        Type::Duration,
        Or("\"60s\""),
        "\"5m\"",
        "temps laissé au démarrage. Au-delà, l'ancienne version reprend ; s'il n'y en a pas, l'instance est relancée.",
    ),
];

pub(crate) const SERVICE_ENV: &[Field] = &[field(
    "<NOM>",
    Type::EnvValue,
    Optional,
    "\"8080\"",
    "valeur de la variable `NOM`. `NOM = { secret = \"db-password\" }` y place un secret, avec un avertissement, car l'environnement d'un processus se lit plus facilement qu'un fichier.",
)
.fields(SERVICE_ENV_SECRET)];

pub(crate) const SERVICE_ENV_SECRET: &[Field] = &[field(
    "secret",
    Type::Name,
    Required,
    "\"db-password\"",
    "`secret` du même namespace dont la valeur est placée dans la variable",
)];

pub(crate) const SERVICE_SECRETS: &[Field] = &[field(
    "<nom>",
    Type::Text,
    Optional,
    "\"/run/secrets/db\"",
    "fichier où l'application lit ce `secret` du même namespace, directement dans `/run/secrets/`",
)];

pub(crate) const SERVICE_CONFIGS: &[Field] = &[field(
    "<nom>",
    Type::Text,
    Optional,
    "\"/etc/app\"",
    "dossier où poser les fichiers de cette `config`, hors des volumes, des `tmpfs` et de `/tmp`, `/run`, `/dev`, `/proc`, `/sys`",
)];

pub(crate) const SERVICE_VOLUME: &[Field] = &[
    field(
        "path",
        Type::Text,
        Required,
        "\"/var/lib/app\"",
        "dossier dans le conteneur, en chemin absolu",
    ),
    field(
        "size",
        Type::Size,
        Optional,
        "\"5Gi\"",
        "taille maximale, au moins `1Mi`. Sans elle, le volume peut remplir tout l'espace de Ruche.",
    ),
    field(
        "ephemere",
        Type::Bool,
        Or("false"),
        "true",
        "espace de travail, dont le contenu peut se perdre : il n'est jamais copié",
    ),
];

const HEURE: Field = field(
    "heure",
    Type::Text,
    Depends("avec `fuseau` ; jamais avec `toutes_les`"),
    "\"03:00\"",
    "heure de la copie automatique, de `\"00:00\"` à `\"23:59\"`, dans le fuseau `fuseau`. Dans un cluster, chaque machine y ajoute un décalage qui ne change pas, 10 minutes au plus",
);
const FUSEAU: Field = field(
    "fuseau",
    Type::Text,
    Depends("obligatoire avec `heure`"),
    "\"Europe/Paris\"",
    "fuseau horaire de `heure`, par son nom IANA",
);
const JOURS: Field = field(
    "jours",
    Type::TextList,
    Optional,
    "[\"lundi\", \"jeudi\"]",
    "jours de copie, de `\"lundi\"` à `\"dimanche\"`, avec `heure`. Sans lui, tous les jours",
);
const TOUTES_LES: Field = field(
    "toutes_les",
    Type::Duration,
    Optional,
    "\"6h\"",
    "à la place de `heure` : intervalle entre deux copies, de `\"1m\"` à `\"168h\"`, compté depuis minuit UTC",
);

/// Quand copier, dans `[sauvegarde]` et dans un `disque`.
pub(crate) const QUAND: [Field; 4] = [HEURE, FUSEAU, JOURS, TOUTES_LES];

/// Sans `ephemere` : Ruche ne copie pas les volumes d'une tâche.
pub(crate) const TACHE_VOLUME: &[Field] = SERVICE_VOLUME.split_at(2).0;

pub(crate) const SERVICE_SAUVEGARDE: &[Field] = &[
    field(
        "vers",
        Type::TextList,
        Required,
        "[\"coffre\"]",
        "noms des `disque` qui reçoivent une copie : de cette machine, d'une autre machine du cluster (`sudo ruche disque accepter <nom>` y est alors à lancer une fois), S3 ou NFS. Deux valent mieux, dont un ailleurs.",
    ),
    field(
        "export",
        Type::Command,
        Optional,
        "[\"pg_dumpall\", \"-U\", \"postgres\", \"--clean\", \"--if-exists\"]",
        "commande lancée dans l'instance ; ce qu'elle écrit sur sa sortie est la copie",
    ),
    field(
        "dossiers",
        Type::TextList,
        Optional,
        "[\"data/config\", \"data/storage\"]",
        "seuls dossiers à copier, rendus dans cet ordre : le nom d'un volume gardé, puis un chemin",
    ),
    field(
        "exclure",
        Type::TextList,
        Optional,
        "[\"data/storage/tmp\"]",
        "dossiers à laisser de côté, écrits de même",
    ),
    field(
        "arret",
        Type::Bool,
        Or("false"),
        "true",
        "arrête le service pendant la copie, puis le relance",
    ),
    field(
        "demarrer_apres",
        Type::TextList,
        Optional,
        "[\"data/config\"]",
        "dossiers qui suffisent au service pour repartir, écrits de même : `ruche restaurer` le relance dès qu'ils sont là, et le reste arrive ensuite. Un seul s'écrit aussi sans crochets",
    ),
    HEURE,
    FUSEAU,
    JOURS,
    TOUTES_LES,
];

pub(crate) const SERVICE_CONTAINER: &[Field] = &[
    field(
        "image",
        Type::Image,
        Required,
        "\"docker.io/library/redis@sha256:0000000000000000000000000000000000000000000000000000000000000000\"",
        "image et son empreinte, soumise aux mêmes contrôles que celle du service",
    ),
    field(
        "exceptions",
        Type::TextList,
        Optional,
        "[\"P10:/chemin/exact\"]",
        "manques acceptés de cette image, comme dans `[image]`",
    ),
    field(
        "cpu",
        Type::Cpu,
        Required,
        "\"200m\"",
        "temps de processeur au plus",
    ),
    field(
        "memory",
        Type::Size,
        Required,
        "\"64Mi\"",
        "mémoire au plus. S'il la dépasse, lui seul est arrêté, puis relancé.",
    ),
    field(
        "probe_tcp",
        Type::Port,
        Optional,
        "6379",
        "port qui répond quand il est prêt : le principal l'attend pour démarrer. Sans lui, le principal part dès que ce conteneur tourne.",
    ),
    field(
        "command",
        Type::Command,
        Optional,
        "[\"/usr/bin/envoi\"]",
        "programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image",
    ),
    field(
        "args",
        Type::Command,
        Optional,
        "[\"redis-server\", \"--save\", \"\"]",
        "remplace le `CMD` de l'image",
    ),
    field(
        "tmpfs",
        Type::TextList,
        Optional,
        "[\"/data\"]",
        "dossiers en mémoire où il peut écrire, 64 Mio au plus chacun",
    ),
    section(
        "env",
        Optional,
        "Ses variables d'environnement. Celles du principal ne lui sont pas données.",
        SERVICE_ENV,
    ),
    section(
        "secrets",
        Optional,
        "Ses secrets, en fichiers.",
        SERVICE_SECRETS,
    ),
    section(
        "volumes",
        Optional,
        "Volumes du service qu'il voit aussi.",
        &[field(
            "<nom>",
            Type::Text,
            Optional,
            "\"/data\"",
            "chemin où il voit ce volume, déclaré par `[volumes.<nom>]`",
        )],
    ),
    section(
        "configs",
        Optional,
        "Ses fichiers de réglages, pris dans des objets `config`.",
        SERVICE_CONFIGS,
    ),
];

pub(crate) const SERVICE_LOAD: &[Field] = &[field(
    "command",
    Type::Command,
    Required,
    "[\"psql\", \"-U\", \"postgres\", \"-q\", \"-o\", \"/dev/null\", \"-v\", \"ON_ERROR_STOP=1\"]",
    "programme et arguments",
)];

pub(crate) const PORTE: &[Field] = &[
    section(
        "ecoute",
        Required,
        "Ce que voit l'extérieur : le nom, et le protocole.",
        PORTE_ECOUTE,
    )
    .notes(&[
        "Le certificat vient de Let's Encrypt : le nom doit pointer vers le serveur et le port 443 être joignable d'Internet. Sans certificat, la `porte` ne répond pas.",
        "Une `porte` `tls` reçoit un port entre 30010 et 30299, pris sur `ports_tcp`. `ruche logs` dit lequel. Ruche l'ouvre dans son propre pare-feu et coupe aussitôt les adresses non admises ; ouvrez-le aussi dans celui de la machine (`ufw`…), de la box ou de l'hébergeur.",
    ]),
    section(
        "vers",
        Required,
        "Le service qui répond, **du même projet** et déjà envoyé.",
        PORTE_VERS,
    ),
];

pub(crate) const PORTE_ECOUTE: &[Field] = &[
    field(
        "type",
        Type::Choice,
        Or("\"https\""),
        "\"https\"",
        "protocole exposé",
    )
    .values(&[
        ("\"https\"", "site web, sur le port 443"),
        ("\"tls\"", "autre protocole, sur un port dédié"),
    ]),
    field(
        "hote",
        Type::Text,
        Required,
        "\"app.example.org\"",
        "nom exact, couvert par les `domaines` du namespace",
    ),
    field(
        "chemin",
        Type::Text,
        Or("\"/\""),
        "\"/api\"",
        "avec `https` : début du chemin servi par cette `porte`",
    ),
    field(
        "http",
        Type::Choice,
        Or("\"refuse\""),
        "\"redirection\"",
        "avec `https` : que faire des visiteurs du port 80",
    )
    .values(&[
        ("\"refuse\"", "le port 80 reste fermé"),
        ("\"redirection\"", "renvoie vers HTTPS"),
        (
            "\"clair\"",
            "sert sans chiffrer, refusé tant que `hsts` est actif",
        ),
    ]),
    field(
        "sources",
        Type::TextList,
        Optional,
        "[\"203.0.113.0/24\"]",
        "avec `tls` : adresses admises. Obligatoire sauf si la `policy` en fixe.",
    ),
    field(
        "certificat_client",
        Type::Choice,
        Or("\"facultatif\""),
        "\"requis\"",
        "avec `tls` : certificat demandé au client",
    )
    .values(&[
        ("\"facultatif\"", "le client n'a pas à en présenter"),
        ("\"requis\"", "refuse un client sans certificat"),
    ]),
];

pub(crate) const PORTE_VERS: &[Field] = &[
    field("service", Type::Name, Required, "\"app\"", "nom du service"),
    field(
        "port",
        Type::Port,
        Required,
        "8080",
        "un des `ports` de ce service",
    ),
];

pub(crate) const ENVOL: &[Field] = &[section(
    "vers",
    Required,
    "Les destinations permises.",
    ENVOL_VERS,
)];

pub(crate) const ENVOL_VERS: &[Field] = &[
    field(
        "domaines",
        Type::TextList,
        Required,
        "[\"api.example.com\", \"*.example.net\"]",
        "noms permis. `api.example.com` ne couvre que ce nom ; `*.example.net` ses sous-domaines.",
    ),
    field(
        "ports",
        Type::PortList,
        Or("[443]"),
        "[443, 8443]",
        "ports permis",
    ),
];

pub(crate) const SECRET: &[Field] = &[
    field(
        "generer",
        Type::Int,
        Depends("`generer` ou `valeur`, pas les deux"),
        "32",
        "longueur d'une valeur tirée au hasard, 4096 au plus. Réappliquer le fichier ne la change pas.",
    ),
    field(
        "valeur",
        Type::Text,
        Depends("`generer` ou `valeur`, pas les deux"),
        "\"à remplacer\"",
        "valeur en clair. Déconseillé : elle reste dans votre fichier.",
    ),
    field(
        "usage",
        Type::Choice,
        Or("\"service\""),
        "\"debug\"",
        "à qui le secret est destiné",
    )
    .values(&[
        ("\"service\"", "aux services du namespace"),
        ("\"debug\"", "aux sessions de débogage seulement"),
    ]),
    field(
        "remplace",
        Type::Name,
        Optional,
        "\"db-password\"",
        "avec `usage = \"debug\"` : le secret du service que celui-ci remplace",
    ),
];

pub(crate) const CONFIG: &[Field] = &[
    section(
        "fichiers",
        Optional,
        "Fichiers à donner aux services, par `[configs]`.",
        &[field(
            "<nom>",
            Type::Text,
            Optional,
            "\"port = 8080\"",
            "contenu du fichier de ce nom, en texte. `{ depuis = \"app.conf\" }` le lit à côté de ce fichier TOML, ou dans un sous-dossier, au moment de `ruche apply`.",
        )],
    ),
    section(
        "valeurs",
        Optional,
        "Variables à donner aux services, par `env_de`.",
        &[field(
            "<NOM>",
            Type::Text,
            Optional,
            "\"fr\"",
            "valeur de la variable de ce nom, entre guillemets même pour un nombre",
        )],
    ),
];

pub(crate) const TACHE: &[Field] = &[
    field(
        "node",
        Type::Name,
        Optional,
        "\"pc\"",
        "machine du cluster qui lance la tâche. Elle seule la lance. Sans lui, une nouvelle tâche va sur le maître choisi et y reste : [guide du cluster](guide-cluster.md).",
    ),
    field(
        "command",
        Type::Command,
        Optional,
        "[\"/bin/nettoyer\", \"--vieux\"]",
        "programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image. Son `CMD` est alors ignoré.",
    ),
    field(
        "args",
        Type::Command,
        Optional,
        "[\"--vieux\"]",
        "remplace le `CMD` de l'image. Sans lui, l'image décide.",
    ),
    field(
        "env_de",
        Type::NameList,
        Optional,
        "[\"reglages\"]",
        "objets `config` du même namespace dont les `[valeurs]` deviennent des variables. Si deux donnent la même, la dernière l'emporte ; `[env]` l'emporte sur toutes.",
    ),
    field(
        "tmpfs",
        Type::TmpfsList,
        Optional,
        "[\"/var/cache/app\", { path = \"/tmp\", size = \"128Mi\" }]",
        "dossiers en mémoire où le programme peut écrire. Ce qui y est écrit compte dans `memory` et disparaît à la fin.",
    )
    .fields(SERVICE_TMPFS),
    section(
        "horaire",
        Required,
        "Quand lancer la tâche : à une heure dite (`heure`), ou à intervalle régulier (`toutes_les`).",
        TACHE_HORAIRE,
    )
    .notes(&[
        "Changement d'heure : la tâche part une fois, et une seule, chaque jour dit. Une heure qui n'existe pas ce jour-là (02:30 au printemps) devient l'heure suivante ; une heure qui existe deux fois compte la première fois.",
        "Si la précédente tourne encore, le passage est sauté. `ruche status` montre les passages sautés et manqués.",
        "Changer l'horaire ne lance rien pour les heures déjà passées.",
    ]),
    section(
        "image",
        Required,
        "L'image à lancer. Une image corrigée par `ruche harden` s'appelle `local/<nom>@sha256:…`.",
        SERVICE_IMAGE,
    ),
    section(
        "resources",
        Required,
        "Ce que le programme peut consommer. Ce sont des plafonds, pas des réservations.",
        SERVICE_RESOURCES,
    ),
    section(
        "env",
        Optional,
        "Variables d'environnement du programme.",
        SERVICE_ENV,
    ),
    section(
        "secrets",
        Optional,
        "Secrets remis au programme sous forme de fichiers.",
        SERVICE_SECRETS,
    ),
    section(
        "configs",
        Optional,
        "Fichiers de réglages, pris dans des objets `config` du même namespace.",
        SERVICE_CONFIGS,
    ),
    section(
        "volumes",
        Optional,
        "Dossiers dont le contenu est gardé d'une exécution à l'autre.",
        &[section("<nom>", Optional, "Un volume, sous le nom de votre choix.", TACHE_VOLUME)],
    )
    .notes(&[
        "Un volume appartient à sa tâche. Elle n'accède pas à ceux d'un service : elle le joint par son nom, comme une autre application.",
        "Il n'est pas dans les copies de `ruche sauvegarde`, qui ne prennent que les services.",
    ]),
];

pub(crate) const TACHE_HORAIRE: &[Field] = &[
    field(
        "heure",
        Type::Text,
        Depends("un seul parmi `heure` et `toutes_les`"),
        "\"03:00\"",
        "heure de départ, de `\"00:00\"` à `\"23:59\"`, dans le fuseau `fuseau`",
    ),
    field(
        "fuseau",
        Type::Text,
        Depends("obligatoire avec `heure`"),
        "\"Europe/Paris\"",
        "fuseau horaire de `heure`, par son nom IANA. `\"UTC\"` ignore les changements d'heure.",
    ),
    field(
        "jours",
        Type::ChoiceList,
        Optional,
        "[\"lundi\", \"jeudi\"]",
        "jours de départ, avec `heure`. Sans lui, tous les jours",
    )
    .values(&[
        ("\"lundi\"", ""),
        ("\"mardi\"", ""),
        ("\"mercredi\"", ""),
        ("\"jeudi\"", ""),
        ("\"vendredi\"", ""),
        ("\"samedi\"", ""),
        ("\"dimanche\"", ""),
    ]),
    field(
        "toutes_les",
        Type::Duration,
        Depends("un seul parmi `heure` et `toutes_les`"),
        "\"15m\"",
        "intervalle, de `\"1m\"` à `\"168h\"`. Il se compte depuis minuit UTC, pas depuis la déclaration : `\"15m\"` part à :00, :15, :30 et :45.",
    ),
    field(
        "rattrapage",
        Type::Duration,
        Or("\"0s\""),
        "\"2h\"",
        "retard admis si la machine était éteinte, ou Ruche verrouillé, à l'heure dite. Au retour, la tâche part une seule fois, même si plusieurs passages ont manqué. Une minute de retard est toujours admise.",
    ),
    field(
        "duree_max",
        Type::Duration,
        Or("\"1h\""),
        "\"30m\"",
        "temps au plus d'une exécution. Au-delà, elle est arrêtée.",
    ),
];

pub(crate) const POLICY: &[Field] = &[
    field(
        "tls_min",
        Type::Choice,
        Or("\"1.2\""),
        "\"1.3\"",
        "version de TLS la plus ancienne acceptée",
    )
    .values(&[
        ("\"1.2\"", "convient à presque tous les clients"),
        ("\"1.3\"", "refuse les clients anciens"),
    ]),
    field(
        "hsts",
        Type::Bool,
        Or("true"),
        "true",
        "dit aux navigateurs de n'utiliser que HTTPS",
    ),
    field(
        "limite_par_ip",
        Type::Int,
        Or("100"),
        "200",
        "requêtes par seconde et par adresse ; `0` retire la limite",
    ),
    field(
        "sources_tcp",
        Type::TextList,
        Optional,
        "[\"203.0.113.0/24\"]",
        "adresses admises par les `porte` `tls` qui n'ont pas de `sources`",
    ),
    section(
        "debug",
        Optional,
        "Images et dépôts réservés au débogage, permis dans tous les namespaces : [guide de débogage](guide-debogage.md).",
        POLICY_DEBUG,
    ),
];

pub(crate) const POLICY_DEBUG: &[Field] = &[
    field(
        "outils",
        Type::Image,
        Optional,
        "\"ghcr.io/moi/outils@sha256:0000000000000000000000000000000000000000000000000000000000000000\"",
        "image d'outils de `ruche debug`",
    ),
    field(
        "outils_trace",
        Type::Image,
        Optional,
        "\"ghcr.io/moi/trace@sha256:0000000000000000000000000000000000000000000000000000000000000000\"",
        "image d'outils du traçage",
    ),
    field(
        "depots",
        Type::TextList,
        Optional,
        "[\"dl-cdn.alpinelinux.org\"]",
        "noms des dépôts de paquets qu'une session peut joindre",
    ),
];

pub(crate) const PERSONNE: &[Field] = &[
    field(
        "uid",
        Type::Int,
        Depends("obligatoire sans `cles`"),
        "1001",
        "numéro du compte Linux (`id -u alice`), unique sur sa machine, différent de 0",
    ),
    field(
        "node",
        Type::Name,
        Optional,
        "\"pc\"",
        "machine du cluster où est ce compte. Sans lui : celle qui a créé le cluster.",
    ),
    field(
        "cles",
        Type::TextList,
        Depends("obligatoire sans `uid`"),
        "[\"ruche-cle1.AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQFEHwov\"]",
        "clés publiques données par `ruche cle` sur ses postes, 8 au plus, pour administrer à distance ; une clé n'appartient qu'à une personne",
    ),
    field(
        "robot",
        Type::Bool,
        Or("false"),
        "false",
        "programme qui déploie seul (GitOps) : aucun code du téléphone, mais une clé sans `uid`, et le seul droit `membre`",
    ),
];

pub(crate) const DROIT: &[Field] = &[
    field(
        "personne",
        Type::Name,
        Required,
        "\"alice\"",
        "nom de la `personne`",
    ),
    field(
        "droits",
        Type::ChoiceList,
        Required,
        "[\"membre\", \"debug\"]",
        "ce que cette personne peut faire dans ce namespace et ses projets",
    )
    .values(&[
        (
            "\"membre\"",
            "gérer services, portes, envols, secrets et configs ; jamais sur `plateforme`",
        ),
        (
            "\"admin\"",
            "gérer aussi les droits ; seulement sur une équipe ou `plateforme`",
        ),
        ("\"debug\"", "ouvrir un conteneur de débogage"),
        (
            "\"debug-tracer\"",
            "tracer l'instance réelle, avec un second facteur",
        ),
    ]),
];

pub(crate) const DEPOT: &[Field] = &[
    field(
        "url",
        Type::Text,
        Required,
        "\"https://gitlab.com/exemple/maison.git\"",
        "adresse HTTPS du dépôt, sans mot de passe",
    ),
    field(
        "branche",
        Type::Text,
        Or("\"main\""),
        "\"main\"",
        "branche suivie. Seul son dernier commit compte.",
    ),
    field(
        "dossier",
        Type::Text,
        Or("\"\""),
        "\"ruche\"",
        "dossier du dépôt où sont les objets, sous-dossiers compris ; sans lui, tout le dépôt",
    ),
    field(
        "acces",
        Type::Name,
        Optional,
        "\"jeton-depot\"",
        "pour un dépôt privé : `secret` de `plateforme` qui contient un jeton en lecture seule, `jeton` ou `utilisateur:jeton`",
    ),
    field(
        "namespaces",
        Type::TextList,
        Required,
        "[\"maison/site\"]",
        "seuls namespaces où le dépôt peut écrire, projets compris ; jamais `plateforme`",
    ),
    field(
        "signatures",
        Type::TextList,
        Optional,
        "[\"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB\"]",
        "clés publiques SSH `ed25519` dont les commits signés passent seuls. Les autres commits, ou tous sans cette liste, attendent `ruche depot accepter`.",
    ),
    field(
        "retirer",
        Type::Bool,
        Or("false"),
        "true",
        "supprime les objets absents du dépôt ; sinon, ils restent. Les données des volumes restent toujours.",
    ),
];

pub(crate) const DISQUE: &[Field] = &[
    field("type", Type::Choice, Required, "\"vm\"", "sorte de disque").values(&[
        ("\"vm\"", "un dossier d'une machine"),
        (
            "\"s3\"",
            "un seau d'un stockage compatible S3, que chaque machine joint elle-même",
        ),
        (
            "\"nfs\"",
            "un export d'un serveur NFS 4.2 ou 4.1, que Ruche monte lui-même, le temps de copier",
        ),
    ]),
    field(
        "machine",
        Type::Name,
        Depends("obligatoire avec `type = \"vm\"`"),
        "\"dsm01\"",
        "machine où se trouve ce dossier",
    ),
    field(
        "dossier",
        Type::Text,
        Depends("obligatoire avec `type = \"vm\"`"),
        "\"/mnt/disque2\"",
        "chemin absolu du dossier, hors de `/var/lib/ruche`",
    ),
    field(
        "adresse",
        Type::Text,
        Depends("obligatoire avec `type = \"s3\"`"),
        "\"https://s3.eu-west-3.amazonaws.com\"",
        "adresse du stockage, `https://hôte` ou `https://hôte:port`. `http://` demande `reseau_local = true`",
    ),
    field(
        "region",
        Type::Text,
        Depends("obligatoire avec `type = \"s3\"`"),
        "\"eu-west-3\"",
        "région du seau ; pour MinIO, `\"us-east-1\"` sauf réglage",
    ),
    field(
        "seau",
        Type::Text,
        Depends("obligatoire avec `type = \"s3\"`"),
        "\"copies\"",
        "nom du seau (`bucket`), déjà créé, avec ses versions gardées",
    ),
    field(
        "prefixe",
        Type::Text,
        Optional,
        "\"ruche\"",
        "avec `type = \"s3\"` : dossier dans le seau ; sans lui, sa racine",
    ),
    field(
        "secret",
        Type::Name,
        Depends("obligatoire avec `type = \"s3\"`"),
        "\"cle-s3\"",
        "`secret` de `plateforme` qui contient la clé d'accès, sur une ligne : `identifiant:clé`",
    ),
    field(
        "reseau_local",
        Type::Bool,
        Or("false"),
        "true",
        "avec `type = \"s3\"` : accepte que l'adresse soit celle d'une machine du réseau local, comme un MinIO à la maison. Sans lui, une adresse privée est refusée",
    ),
    field(
        "serveur",
        Type::Text,
        Depends("obligatoire avec `type = \"nfs\"`"),
        "\"nas.maison\"",
        "nom ou adresse du serveur NFS",
    ),
    field(
        "export",
        Type::Text,
        Depends("obligatoire avec `type = \"nfs\"`"),
        "\"/volume1/copies\"",
        "chemin absolu que ce serveur exporte ; ne le montez pas vous-même",
    ),
    field(
        "usage",
        Type::Choice,
        Required,
        "\"sauvegarde\"",
        "à quoi sert ce disque",
    )
    .values(&[("\"sauvegarde\"", "il reçoit des copies")]),
    field(
        "defaut",
        Type::Bool,
        Or("false"),
        "true",
        "reçoit les copies des services `stateful` qui n'ont pas de `[sauvegarde]` ; un seul par machine, et un `s3` ou un `nfs` vaut pour toutes",
    ),
    HEURE,
    FUSEAU,
    JOURS,
    TOUTES_LES,
    field(
        "debit_max",
        Type::Size,
        Optional,
        "\"5Mi\"",
        "avec `type = \"vm\"` : octets par seconde, au plus, que chaque autre machine du cluster envoie sur ce disque, `\"64Ki\"` au moins ; sans lui, la moitié de ce que le lien sait porter ; les copies de cette machine et les restaurations ne sont pas bridées",
    ),
    field(
        "part_max",
        Type::Int,
        Optional,
        "50",
        "avec `type = \"vm\"` : part du disque que chaque autre machine du cluster peut occuper, corbeille comprise, de 1 à 95 centièmes ; sans elle, 50",
    ),
];

/// Tous les types, dans l'ordre de [`Kind::ALL`].
pub static RESOURCES: [Resource; Kind::ALL.len()] = [
    Resource {
        kind: Kind::Namespace,
        summary: "une équipe ou un projet, et ce qui y est permis",
        place: "`plateforme` pour une équipe, l'équipe pour un projet",
        kube: &["Namespace"],
        notes: &[
            "Une équipe se crée dans `plateforme`, un projet dans son équipe. Un service va dans un projet ; dans l'équipe s'il doit servir à plusieurs projets (`export`).",
            "Un projet hérite de son équipe. S'il écrit ses propres valeurs, il ne peut que restreindre : ni registre, ni domaine, ni port en plus, ni niveau moins strict.",
        ],
        example: r#"api = "ruche/v1"
kind = "namespace"
name = "maison"
namespace = "plateforme"
registres = ["docker.io", "ghcr.io"]
domaines = ["example.org"]
ports_tcp = 0

[images]
niveau = "durci"
"#,
        fields: NAMESPACE,
    },
    Resource {
        kind: Kind::Service,
        summary: "une application : une image, en une ou plusieurs copies",
        place: "un projet, ou une équipe pour servir à tous ses projets",
        kube: &["Deployment", "StatefulSet", "Service"],
        notes: &[
            "Les services d'un même projet se joignent par leur nom. Pour être visible de l'extérieur, il faut une `porte` ; pour joindre Internet, un `envol`.",
            "La racine du conteneur est en **lecture seule**. L'application n'écrit que dans ses volumes, ses `tmpfs`, `/tmp` et `/run`.",
        ],
        example: r#"api = "ruche/v1"
kind = "service"
name = "app"
namespace = "maison/site"
ports = [8080]
tmpfs = ["/var/cache/app", { path = "/tmp", size = "128Mi" }]

[image]
ref = "docker.io/organisation/app@sha256:0000000000000000000000000000000000000000000000000000000000000000"

[resources]
cpu = "500m"
memory = "256Mi"

[probe]
http = "/healthz"
port = 8080

[env]
DB_HOST = "postgres"
DB_PASSWORD_FILE = "/run/secrets/db"

[secrets]
db-password = "/run/secrets/db"

[volumes.data]
path = "/var/lib/app"
size = "5Gi"

[sauvegarde]
vers = ["coffre"]
dossiers = ["data"]
"#,
        fields: SERVICE,
    },
    Resource {
        kind: Kind::Porte,
        summary: "l'entrée depuis l'extérieur : un nom, vers un service",
        place: "le projet du service",
        kube: &["Ingress", "IngressRoute"],
        notes: &[],
        example: r#"api = "ruche/v1"
kind = "porte"
name = "app"
namespace = "maison/site"

[ecoute]
hote = "app.example.org"

[vers]
service = "app"
port = 8080
"#,
        fields: PORTE,
    },
    Resource {
        kind: Kind::Envol,
        summary: "la sortie vers Internet : les noms qu'un namespace peut joindre",
        place: "une équipe, et le projet qui sort",
        kube: &["NetworkPolicy"],
        notes: &[
            "Sans `envol`, un service ne joint aucun nom extérieur. Une sortie de projet doit aussi être permise par un `envol` de son équipe : il en faut donc deux, comme dans `examples/maison/3-envols`.",
            "L'application sort par le proxy de Ruche, dont elle reçoit l'adresse dans `HTTPS_PROXY`. Si elle ignore cette variable, elle ne sort pas : voir [Joindre Internet](guide-depuis-kubernetes.md#joindre-internet).",
        ],
        example: r#"api = "ruche/v1"
kind = "envol"
name = "api"
namespace = "maison"

[vers]
domaines = ["api.example.com", "*.example.net"]
ports = [443]
"#,
        fields: ENVOL,
    },
    Resource {
        kind: Kind::Secret,
        summary: "un mot de passe ou une clé, gardé chiffré",
        place: "le namespace des services qui l'utilisent",
        kube: &["Secret"],
        notes: &[
            "Pour imposer une valeur existante sans l'écrire dans un fichier : `ruche secret set`, voir [Reprendre un secret](guide-depuis-kubernetes.md#reprendre-un-secret).",
        ],
        example: r#"api = "ruche/v1"
kind = "secret"
name = "db-password"
namespace = "maison/site"
generer = 32
"#,
        fields: SECRET,
    },
    Resource {
        kind: Kind::Policy,
        summary: "les règles du serveur, valables pour tous",
        place: "`plateforme` seulement",
        kube: &[],
        notes: &[],
        example: r#"api = "ruche/v1"
kind = "policy"
name = "serveur"
namespace = "plateforme"
tls_min = "1.2"
hsts = true
limite_par_ip = 100
"#,
        fields: POLICY,
    },
    Resource {
        kind: Kind::Personne,
        summary: "un compte de la machine, ou quelqu'un qui administre à distance avec sa clé",
        place: "`plateforme` seulement",
        kube: &["User"],
        notes: &[
            "Sans objet `droit`, une personne ne peut rien faire. Suite : [Donner accès à d'autres personnes](guide-demarrage.md#6-donner-accès-à-dautres-personnes), [Administrer sans SSH](guide-acces-distant.md).",
        ],
        example: r#"api = "ruche/v1"
kind = "personne"
name = "alice"
namespace = "plateforme"
uid = 1001
"#,
        fields: PERSONNE,
    },
    Resource {
        kind: Kind::Droit,
        summary: "ce qu'une personne peut faire dans un namespace",
        place: "le namespace concerné ; vaut aussi pour ses projets",
        kube: &["Role", "RoleBinding"],
        notes: &[],
        example: r#"api = "ruche/v1"
kind = "droit"
name = "alice-site"
namespace = "maison/site"
personne = "alice"
droits = ["membre", "debug"]
"#,
        fields: DROIT,
    },
    Resource {
        kind: Kind::Config,
        summary: "des réglages, en fichiers ou en variables, remis à des services",
        place: "le namespace des services qui l'utilisent",
        kube: &["ConfigMap"],
        notes: &[
            "Une `config` n'est **pas chiffrée**, et tout membre du namespace peut la lire. Un fichier qui contient un mot de passe est un `secret`, remis par `[secrets]`.",
            "Un service la reçoit par `[configs]` (fichiers) ou `env_de` (variables). La changer remplace ses instances. Tant qu'un service s'en sert, elle ne se supprime pas.",
            "`[fichiers]`, `[valeurs]` ou les deux. 256 Kio au plus, en texte UTF-8.",
        ],
        example: r#"api = "ruche/v1"
kind = "config"
name = "reglages"
namespace = "maison/site"

[fichiers]
"app.conf" = """
port = 8080
langue = fr
"""

[valeurs]
LANGUE = "fr"
"#,
        fields: CONFIG,
    },
    Resource {
        kind: Kind::Tache,
        summary: "un programme lancé à heure dite, qui finit",
        place: "un projet, ou une équipe",
        kube: &["CronJob", "Job"],
        notes: &[
            "Elle s'écrit comme un `service`, sans port ni sonde : personne ne la joint. Elle joint les services du projet par leur nom, et Internet par un `envol`.",
            "Une seule machine la lance, jamais deux fois en même temps. Elle a réussi si son programme sort avec le code 0. Un échec ne la relance pas : elle repart à l'heure suivante, ou tout de suite par `ruche tache lancer <nom>`.",
            "`ruche status` montre le prochain départ et le dernier résultat, `ruche tache <nom>` les 10 derniers, `ruche logs <nom>` ce qu'elle a écrit la dernière fois. `ruche stop <nom>` la suspend.",
            "Une tâche et un service du même namespace ne portent pas le même nom.",
        ],
        example: r#"api = "ruche/v1"
kind = "tache"
name = "nettoyage"
namespace = "maison/site"
command = ["/app/nettoyer", "--vieux"]

[horaire]
heure = "03:00"
jours = ["lundi", "jeudi"]
fuseau = "Europe/Paris"
rattrapage = "2h"
duree_max = "30m"

[image]
ref = "docker.io/organisation/app@sha256:0000000000000000000000000000000000000000000000000000000000000000"

[resources]
cpu = "500m"
memory = "256Mi"
"#,
        fields: TACHE,
    },
    Resource {
        kind: Kind::Disque,
        summary: "un endroit où Ruche range les copies des services",
        place: "`plateforme` seulement",
        kube: &[],
        notes: &[
            "Un service le nomme dans `[sauvegarde]` : `ruche explain service.sauvegarde`. Tant qu'un service le nomme, il ne se supprime pas.",
            "Un disque de la même machine ne protège pas de la perte de cette machine.",
            "Avec `heure` et `fuseau`, ou `toutes_les`, Ruche y copie de lui-même son état et les services qui y vont. Un service qui a son propre horaire dans `[sauvegarde]` suit le sien. Sans aucun horaire, rien ne part seul : `ruche sauvegarde lancer`.",
            "Un `s3` se joint de chaque machine. La clé d'accès va dans un `secret` de `plateforme`, `identifiant:clé`. Le seau garde ses anciennes versions, et la clé ne peut pas les effacer : `ruche disque` signale l'inverse. [Droits à donner](reference-sauvegarde.md#dans-un-stockage-s3).",
            "Un `nfs` se joint aussi de chaque machine. Il ne reçoit que des données chiffrées, mais n'a pas d'effacement différé : un pirate qui tient la machine peut y détruire les copies.",
            "Le nom `interne` est pris : c'est le disque de Ruche dans `ruche disque`.",
        ],
        example: r#"api = "ruche/v1"
kind = "disque"
name = "coffre"
namespace = "plateforme"
type = "vm"
machine = "dsm01"
dossier = "/mnt/disque2"
usage = "sauvegarde"
heure = "03:00"
fuseau = "Europe/Paris"
"#,
        fields: DISQUE,
    },
    Resource {
        kind: Kind::Depot,
        summary: "un dépôt Git que Ruche lit et applique tout seul",
        place: "`plateforme` seulement",
        kube: &[
            "Application",
            "AppProject",
            "GitRepository",
            "Kustomization",
        ],
        notes: &[
            "Ruche lit la branche toutes les minutes, sans port à ouvrir, puis applique tout le dossier, ou rien : [guide](guide-depot-git.md).",
            "Le dépôt agit comme un membre des `namespaces` nommés : il y gère services, portes, envols, secrets, configs et tâches, et rien d'autre. N'y mettez ni `namespace`, ni `personne`, ni `droit`.",
            "Un `secret` avec `valeur` est refusé : le mot de passe resterait dans l'historique de Git. Utilisez `generer`, puis `ruche secret set` si besoin.",
        ],
        example: r#"api = "ruche/v1"
kind = "depot"
name = "maison"
namespace = "plateforme"
url = "https://gitlab.com/exemple/maison.git"
branche = "main"
dossier = "ruche"
acces = "jeton-depot"
namespaces = ["maison/site"]
signatures = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB"]
"#,
        fields: DEPOT,
    },
];

/// Ce que Ruche crée lui-même : cela se consulte, mais ne s'écrit pas.
#[derive(Debug)]
pub struct Notion {
    /// Nom.
    pub name: &'static str,
    /// Rôle, en une ligne.
    pub summary: &'static str,
    /// Objets de Kubernetes comparables.
    pub kube: &'static [&'static str],
    /// Explication, un paragraphe chacune.
    pub notes: &'static [&'static str],
    /// Commande qui le montre.
    pub show: &'static str,
}

/// Toutes ces notions.
pub static NOTIONS: [Notion; 3] = [
    Notion {
        name: "instance",
        summary: "le conteneur en marche d'un service",
        kube: &["Pod"],
        notes: &[
            "Ruche la crée à partir de l'objet `service`, et la remplace quand le service change ou que sa sonde échoue. `ruche logs` et `ruche debug` s'adressent au service, pas à elle.",
            "Un service sans volume garde son ancienne instance jusqu'à ce que la nouvelle soit prête. Avec un volume, l'ancienne s'arrête d'abord.",
        ],
        show: "ruche status",
    },
    Notion {
        name: "volume",
        summary: "un dossier chiffré qui garde les données d'un service",
        kube: &["PersistentVolumeClaim", "PersistentVolume"],
        notes: &[
            "Il naît de la section `[volumes.<nom>]` d'un service : `ruche explain service.volumes`. Il reste sur le disque quand le service est supprimé.",
        ],
        show: "ruche status",
    },
    Notion {
        name: "noeud",
        summary: "une machine où tourne Ruche, seule ou reliée à d'autres",
        kube: &["Node"],
        notes: &[
            "Un seul programme y fait tout : il garde l'état, lance les conteneurs, sert les `porte` et contrôle les sorties. Il n'y a pas de rôles séparés à installer.",
            "Des machines reliées se reconnaissent et se surveillent. L'une est le maître, les autres sont second ou témoin ; un témoin, par exemple un serveur loué, ne peut ni ouvrir les secrets des autres ni leur donner d'ordres. Dans cette version, chacune garde ses propres services et réglages : [relier plusieurs machines](guide-cluster.md).",
        ],
        show: "ruche node",
    },
];

/// Autres mots de Kubernetes, et où en lire l'équivalent.
const FROM_KUBE: [(&str, &str); 10] = [
    ("emptyDir", "service.tmpfs"),
    ("livenessProbe", "service.probe"),
    ("readinessProbe", "service.probe"),
    ("startupProbe", "service.demarrage"),
    ("limits", "service.resources"),
    ("container", "instance"),
    ("sidecar", "service.containers"),
    ("initContainer", "service.containers"),
    ("PVC", "volume"),
    ("PV", "volume"),
];

/// Équivalent d'un objet de Kubernetes, à donner à [`find`].
pub fn from_kube(word: &str) -> Option<&'static str> {
    let word = word.to_lowercase();
    // `pods` comme `pod`.
    let same = |k: &str| {
        let k = k.to_lowercase();
        word == k || word.strip_suffix('s') == Some(&k)
    };
    let kinds = RESOURCES.iter().map(|r| (r.kube, r.kind.as_str()));
    let notions = NOTIONS.iter().map(|n| (n.kube, n.name));
    kinds
        .chain(notions)
        .find(|(kube, _)| kube.iter().any(|k| same(k)))
        .map(|(_, name)| name)
        .or_else(|| {
            let found = FROM_KUBE.iter().find(|(k, _)| same(k));
            found.map(|(_, path)| *path)
        })
}

/// Ce que désigne un chemin comme `service.probe.interval`.
#[derive(Debug, Clone)]
pub enum Found {
    /// Un type d'objet.
    Resource(&'static Resource),
    /// Un de ses champs : les sections traversées, puis lui.
    Field(&'static Resource, Vec<&'static Field>),
    /// Une notion.
    Notion(&'static Notion),
}

/// Chemin sans réponse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFound {
    /// Partie inconnue.
    pub word: String,
    /// Où elle a été cherchée ; vide pour un type d'objet.
    pub within: String,
    /// Ce qui existe à cet endroit.
    pub known: Vec<&'static str>,
}

impl NotFound {
    /// Le chemin que la personne voulait sans doute écrire.
    pub fn closest(&self) -> Option<String> {
        let c = crate::validate::closest(&self.word, &self.known)?;
        Some(match self.within.as_str() {
            "" => c.to_owned(),
            w => format!("{w}.{c}"),
        })
    }
}

impl Resource {
    /// Description d'un type.
    pub fn of(kind: Kind) -> &'static Resource {
        &RESOURCES[kind as usize]
    }

    /// Champs communs, puis ceux de ce type.
    pub fn all_fields(&self) -> impl Iterator<Item = &'static Field> + use<> {
        COMMON.iter().chain(self.fields)
    }
}

/// Cherche un type, un de ses champs ou une notion.
///
/// Un nom choisi par l'auteur peut être sauté : `service.volumes.size`,
/// `service.volumes.data.size` et `service.volumes.<nom>.size` se valent.
pub fn find(path: &str) -> Result<Found, NotFound> {
    let mut parts = path.split('.');
    let first = parts.next().unwrap_or_default();
    let Some(kind) = Kind::parse(first) else {
        if let Some(n) = NOTIONS.iter().find(|n| n.name == path) {
            return Ok(Found::Notion(n));
        }
        let kinds = Kind::ALL.iter().map(|k| k.as_str());
        return Err(NotFound {
            word: first.to_owned(),
            within: String::new(),
            known: kinds.chain(NOTIONS.iter().map(|n| n.name)).collect(),
        });
    };
    let r = Resource::of(kind);
    let mut within = first.to_owned();
    let mut chain: Vec<&'static Field> = Vec::new();
    let mut level: Vec<&'static Field> = r.all_fields().collect();
    for word in parts {
        let named = |l: &[&'static Field]| l.iter().copied().find(|f| f.name == word);
        match level[..] {
            [free] if free.is_free() => {
                chain.push(free);
                chain.extend(named(&free.fields.iter().collect::<Vec<_>>()));
            }
            _ => match named(&level) {
                Some(f) => chain.push(f),
                None => {
                    return Err(NotFound {
                        word: word.to_owned(),
                        within,
                        known: level.iter().map(|f| f.name).collect(),
                    });
                }
            },
        }
        within = format!("{within}.{word}");
        level = chain.last().into_iter().flat_map(|f| f.fields).collect();
    }
    Ok(match chain.is_empty() {
        true => Found::Resource(r),
        false => Found::Field(r, chain),
    })
}
