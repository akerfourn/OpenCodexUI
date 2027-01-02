# Plan du mode distant

Le premier objectif est de reprendre sur téléphone une conversation lancée
dans OpenCodexUI, de lire les réponses en direct et d'envoyer un message.
Le mode distant s'appuie exclusivement sur le backend Rust. Dans la première
version, Electron lance le daemon avec `--app-stdio` comme aujourd'hui.
L'instance est joignable tant que ce processus tourne et que l'accès distant
est activé. La connexion automatique après appairage est réglable par instance.
[Démarrage du daemon dans Electron][desktop-backend]

```mermaid
flowchart LR
    Desktop["Electron"] <-->|IPC local| Daemon["Daemon Rust local"]
    Daemon -->|ouvre une connexion WSS| Relay["Relais auto-hébergé"]
    Web["Navigateur"] -->|HTTPS et WSS| Relay
    Daemon --> History[("Historique local")]
    Relay --> Accounts[("Comptes et appairages")]
```

Le poste local conserve l'historique et exécute les tours Codex. L'interface
desktop et le web consultent la même instance. À terme, un service utilisateur
peut gérer la durée de vie de ce daemon et exposer un IPC local aux différentes
interfaces. Les deux modes de démarrage devront partager le même profil et
garantir un seul processus propriétaire de son état.

## 1. Préparer le daemon pour deux clients

Le daemon Rust exécute les tours et fournit à chaque interface ses propres
lectures de l'historique, un instantané du tour en cours et un flux de
changements ordonnés. Les clients gèrent leur navigation et réconcilient
l'affichage optimiste des messages avec l'état confirmé par le daemon.
[Historique Rust][chat-history] [Envoi côté Rust][native-chat]

- [x] Ajouter une lecture paginée qui retourne sa réponse au demandeur, avec
  un curseur propre à la lecture. S'appuyer sur la lecture en cache déjà
  utilisée par `threads.readReadonly`. Chaque interface gère sa sélection,
  son défilement et ses brouillons. Les opérations portent explicitement les
  identifiants de source et de conversation.
- [x] Exposer un instantané du tour en cours avec son état, les messages et
  steers publiés par Codex, les résumés de réflexion reçus, le texte
  partiel et les approbations en attente. Les items portent leur
  identifiant Codex pour réconcilier l'affichage optimiste du client.
- [x] Raccorder l'instantané aux événements ordonnés par conversation. Après
  une reconnexion, reprendre à partir de la dernière révision connue ou
  recharger un instantané si le flux comporte un trou. La reprise utilise
  l'état en mémoire et l'historique durable du poste.
- [x] Vérifier qu'une nouvelle tentative d'envoi avec le même identifiant de
  requête récupère l'état du premier envoi. Garder côté daemon un état
  durable pour corréler demande, acteur, conversation et résultat. Si l'accusé
  de réception de Codex est incertain, réconcilier avant toute réémission.

### Premier incrément testable

La requête Rust `threads.readPage` reçoit `sourceId`, `threadId` et un
`cursor` facultatif. Elle charge les tours les plus récents par défaut et
renvoie les tours dans l'ordre chronologique avec un `nextCursor`. Le
client renvoie ce curseur pour charger la page plus ancienne. Le daemon
garde les 512 derniers curseurs en mémoire, liés à la source et à la
conversation. Le client recharge la page la plus récente après un
redémarrage, quand un curseur sort de la mémoire ou si le point de reprise
est supprimé. La lecture utilise Codex et se replie sur le cache local
lorsque la source est indisponible.

Les [tests Rust][history-test] valident deux lecteurs dans un seul processus
avec 45 tours. A lit les tours 26 à 45, puis 6 à 25. B ouvre le même chat
et reçoit les tours 26 à 45. A reçoit ensuite les tours 1 à 5, alors que B
peut encore charger les tours 6 à 25. Les tests vérifient aussi la position
du bureau, le rejeu d'un curseur, la lecture hors ligne et l'invalidation
des curseurs après la suppression d'une conversation.

### Deuxième incrément testable

La requête `threads.readActiveTurn` lit le tour actif par source et
conversation. Elle retourne `turn` et `pendingApprovals`. Le daemon
construit l'instantané en mémoire dans la boucle qui reçoit les événements
Codex. Il accumule le texte et les résumés de réflexion fournis par Codex
par identifiant d'item. Pour chaque résumé, il regroupe les fragments par
partie. Une fois le tour fini ou la source fermée, `turn` vaut `null`.
[Réception des événements Codex][session-events]

Le tour a un état actif dès son démarrage. La vue peut afficher « En cours
de réflexion » avant le premier fragment, puis remplir le bloc Réflexion
avec les résumés reçus. Le test Rust relit le tour au démarrage, pendant la
réflexion et lorsqu'il attend une approbation. Il vérifie la déduplication
par identifiant des messages de steer, y compris pour deux envois séparés
du même texte. À la fin du tour, `threads.readPage` retrouve la réponse
finale avec le même identifiant. [Tests du flux][live-test]

### Ouvrir et reprendre le flux d'une conversation

En mode Rust, le daemon joint l'instantané actif à `thread.opened` au
moment de publier cet événement. L'ouverture inclut une position de flux.
Le chat applique ensuite les événements `thread.live.updated` dans
l'ordre de leurs révisions et ignore celles déjà intégrées.

`threads.resumeLive` rejoue les révisions manquantes pour la source et la
conversation demandées. Le journal conserve jusqu'à 128 événements et
256 Kio par conversation, dans une limite de 128 conversations. Une
position expirée reçoit une page d'historique et un nouvel instantané.
Une modification de l'historique ou la fermeture de la source invalide
les positions concernées.

Les tests ouvrent un tour pendant la réflexion, simulent la perte d'un
fragment et vérifient la reprise avec des fragments arrivés en cours de
rejeu. Ils couvrent aussi le rechargement après expiration et la
réconciliation du message initial envoyé de façon optimiste.
[Test du daemon][live-test] [Tests du front][live-ui-test]

### Reprendre un envoi après une coupure

Avec la capacité `idempotentTurnSends`, le client peut fournir un UUID
`clientRequestId` à `turn.start` et à `turn.steer`. Il conserve la demande
et renvoie le même UUID avec le même contenu pour reprendre l'envoi. Le
daemon lie la clé à l'acteur du profil local, à la demande et à la
conversation dans SQLite. Le reçu contient une empreinte de la demande et
les identifiants nécessaires à sa reprise.

Une demande confirmée retourne le même `threadId` et le même `turnId`,
même après redémarrage. Si la réponse Codex se perd, le daemon recherche le
message exact dans les événements reçus et, lors d'une nouvelle tentative,
dans l'historique récent. Pour un steer, le message doit aussi appartenir au
tour attendu. Tant que la confirmation manque, la réponse porte
`status: "unconfirmed"` et le daemon garde le reçu pour une prochaine
vérification. Une création implicite dont l'identifiant reste inconnu
retourne cet état avec `threadId: null`.
[Contrat Codex du message utilisateur][codex-user-message]

Les tests couvrent un envoi répété pendant un tour, des steers distincts
avec un texte identique et la reprise après la perte d'un accusé de
réception. Ils vérifient également que le daemon refuse une clé réutilisée
avec un autre contenu ou une autre destination. [Tests Rust][send-test]

### Compatibilité Electron pendant la migration

Le backend actif porte l'historique, les tours, les messages confirmés et
les approbations. Le front présente ces données et gère sa navigation, ses
brouillons, son défilement et l'affichage optimiste des envois. Il utilise
le même contrat `request` et `onEvent` pour les modes Electron.
[Contrat de transport][ui-transport]

- En mode `rust`, le processus principal Electron transporte les requêtes
  entre l'IPC du renderer et les trames JSON du daemon sur stdin/stdout.
  Rust exécute la demande et produit les événements de chat. Electron
  assure aussi les actions natives, dont les dialogues et l'ouverture du
  terminal. [Pont Electron vers Rust][desktop-backend]
- En mode `legacy`, Electron appelle le runtime TypeScript pour les
  opérations de chat.
- En mode `daemon`, le superviseur Rust s'appuie sur le worker TypeScript
  pour les opérations de compatibilité. [Sélection du mode][backend-mode]

Les opérations communes à plusieurs modes utilisent le même contrat.
Le mode Rust annonce les capacités `activeTurnSnapshot`,
`paginatedThreadHistory`, `liveThreadReplay` et `idempotentTurnSends` dans
`app.bootstrap`. Le chat suit le flux ordonné lorsqu'il reçoit un instantané
actif. L'appairage distant relève aussi du mode Rust. Le chat utilise les
requêtes d'ouverture et de pagination existantes sur le backend Node. La
sélection d'un autre backend s'applique au prochain lancement, sur le
même profil et le même cache SQLite.

## 2. Appairer et connecter une instance

Le relais héberge les comptes et leurs sessions web. Un utilisateur se
connecte au site puis approuve l'appairage lancé depuis les réglages locaux.
Les sessions du navigateur et les identifiants du daemon ont chacun leur
cycle de vie. L'installation auto-hébergée gère sa propre authentification.
Le choix de la méthode de connexion, par exemple des passkeys via WebAuthn,
doit aller de pair avec le mécanisme de création et de récupération du compte.

Pour l'appairage, partir du flux d'autorisation d'appareil de la RFC 8628.
Le daemon conserve un secret temporaire et affiche un code court. L'utilisateur
saisit ce code sur le site et vérifie l'instance à associer à son compte.
Le daemon échange son secret contre un jeton révocable lié à cette instance.
L'interface locale affiche le compte associé et les droits partagés avant
l'activation. Les codes expirent, sont consommés une fois et les essais sont
limités. PKCE concerne le flux OAuth avec redirection. Il lie l'échange du
code d'autorisation au client qui a lancé la connexion. Si on adopte ce flux,
le serveur OAuth peut être auto-hébergé.
[RFC 8628][device-flow] [RFC 7636][pkce]

- [x] Livrer le parcours d'appairage, de présence et de révocation.
  Le relais Rust sert une page mobile, avec des comptes créés localement
  par clé d'accès. Le navigateur confirme le code. OpenCodexUI affiche le
  compte avant l'activation. Le daemon ouvre le WebSocket sortant, garde
  son jeton dans le profil et propose la connexion automatique au lancement.
  [Guide de test du relais](remote-relay-quickstart.md)
- [x] Gérer le partage des projets en lecture seule depuis le poste.
  Le mode par défaut exige une validation par projet. Le mode global
  couvre les projets avec source, y compris les nouveaux, à l'exception
  des projets exclus. Les choix se règlent dans **Options du projet** et
  restent liés à l'appairage. Les partages précédents sont repris dans le
  mode par défaut.
- [ ] Ajouter le droit d’écriture et faire porter l’identité distante
  vérifiée par le daemon jusqu’aux demandes et aux reçus d’envoi.
- [ ] Côté relais, authentifier séparément le navigateur et le daemon.
  Valider l'origine du WebSocket web et la session, limiter la taille et la
  fréquence des requêtes, vérifier les droits à chaque action et fermer les
  abonnements qui perdent leurs droits. Côté daemon, valider chaque action
  dans le périmètre accordé et vérifier sa source et sa conversation.
  Réserver les opérations hôte et les décisions d'approbation au desktop.
  [Recommandations OWASP sur les WebSockets][owasp-ws]
- [x] Conserver les comptes, les sessions, les appairages et la révocation
  dans SQLite. La présence et les connexions actives restent en mémoire.
- [x] Relayer les requêtes de lecture autorisées et le rejeu des événements
  avec une file bornée par poste. Le navigateur interroge le relais uniquement
  sur la conversation visible. À chaque lecture, le relais valide la session
  et l’appairage, puis le daemon vérifie le projet et la conversation.
  Le daemon reste propriétaire de l’historique et des tours.

Valider qu'un compte voit uniquement ses instances appairées, qu'une action
hors du périmètre partagé est refusée et qu'une révocation prend effet sur une
connexion ouverte. Vérifier la reconnexion du daemon et l'affichage de sa
disponibilité après redémarrage du relais.

### Confiance dans le relais

HTTPS et WSS chiffrent les deux liaisons. Le service qui termine TLS peut lire
les messages qu'il relaie. La première version suppose donc un relais de
confiance, administré par la personne ou l'équipe qui l'héberge.

Une autorisation locale par profil de navigateur pourrait réduire le risque
lié au vol d'une session web, au prix d'un appairage et d'une révocation par
appareil autorisé. Protéger le contenu face à un relais compromis exige aussi
un chiffrement de bout en bout avec un protocole éprouvé, une vérification des
identités aux extrémités et une distribution du client indépendante de ce
relais. Ces deux options pourront être évaluées après le premier parcours.

## 3. Livrer le parcours web mobile

- [x] Afficher les postes et leur disponibilité, les projets partagés, les
  conversations indexées et leur historique paginé. Le lecteur mobile suit
  les réponses et les résumés de réflexion, affiche la reconnexion et indique
  les approbations à traiter sur le poste. Le paquet serveur utilise le même
  parseur Markdown que le chat desktop.
- [ ] Ajouter le composeur mobile, l'envoi de texte et l'interruption avec
  le droit d'écriture. Les règles Codex locales s'appliquent aux tours web.
  L'envoi de steer, les pièces jointes et les aperçus de fichiers pourront
  étendre ce périmètre.
- [ ] Réutiliser dans `opencodex-ui` le rendu Markdown, la timeline, le
  composeur et la logique de rapprochement entre messages et événements,
  avec leurs tests. Extraire au besoin les dépendances à la fenêtre et à
  l'état de navigation desktop. Brancher le chat sur `request` et
  `onEvent`, avec un transport Electron et un transport web. Les deux
  interfaces composent ces éléments selon leur navigation.
  [Contrat de transport][ui-transport]

Valider le parcours sur mobile avec Electron ouvert. Poser une question sur
le poste, suivre la réponse sur le téléphone, envoyer un message depuis le
téléphone et le retrouver dans le même chat sur le poste.

## 4. Publier le web et le desktop à leur rythme

Garder un monorepo pour partager les composants, les contrats et les tests.
La proposition est de placer le front dans `apps/remote-web` et d'ajouter un
binaire Rust dédié au relais. Les opérations distantes forment une surface
limitée avec des DTO partagés et un protocole réseau versionné. À la connexion,
les pairs choisissent une version commune et annoncent leurs capacités. En cas
d'incompatibilité, l'interface indique le composant à mettre à jour.

- [x] Produire un `.deb` serveur qui contient le relais et le front statique,
  avec un service systemd sous un utilisateur dédié. Conserver les données
  d'appairage dans un répertoire d'état et tester leur conservation après
  mise à jour. Servir le front et l’API sous une même origine HTTPS via un
  reverse proxy. Le workflow de release joint le paquet serveur `amd64`
  aux artefacts desktop. [Guide d’installation](remote-relay-server.md)
- [ ] Publier aussi le binaire du relais et le front statique séparément.
- [ ] Créer un workflow et une version propres au web et au relais, par
  exemple avec des tags `remote-v…`. Le workflow desktop prépare déjà une
  release sur les pushes `main` et `dev` et ne lance les builds de release
  que si les conditions de version ou de tag sont remplies. Cibler les
  packages de chaque produit dans leurs builds et tests. Exécuter les deux
  validations quand un contrat ou composant partagé évolue.
  [Workflow desktop actuel][desktop-release]
  [Filtres GitHub Actions][github-filters]
- [ ] Tester une mise à jour du front et du relais avec un daemon de la
  version précédente, dans la plage déclarée compatible. Vérifier qu'une
  publication web seule ne déclenche aucun packaging Electron et que le
  `.deb` fonctionne avec une installation neuve et une installation appairée.

[desktop-backend]:
  ../apps/electron-app/src/main/backend/DaemonDesktopBackend.ts
[backend-mode]: ../apps/electron-app/src/main/backend/openDesktopBackend.ts
[chat-history]: ../rust/daemon/src/native_chat_history.rs
[native-chat]: ../rust/daemon/src/native_chat.rs
[history-test]: ../rust/daemon/tests/native_conversations_stdio.rs
[session-events]: ../rust/daemon/src/native_sessions.rs
[live-test]: ../rust/daemon/tests/support/native_active_turn.rs
[live-ui-test]: ../packages/opencodex-ui/test/chatStore/liveStream.test.ts
[send-test]: ../rust/daemon/tests/support/native_chat_send.rs
[codex-user-message]:
  https://github.com/openai/codex/blob/rust-v0.148.0/codex-rs/app-server/README.md#items
[ui-transport]: ../packages/opencodex-protocol/src/transport.ts
[desktop-release]: ../.github/workflows/release.yml
[device-flow]: https://www.rfc-editor.org/rfc/rfc8628.html
[pkce]: https://www.rfc-editor.org/rfc/rfc7636.html
[owasp-ws]:
  https://cheatsheetseries.owasp.org/cheatsheets/WebSocket_Security_Cheat_Sheet
[github-filters]:
https://docs.github.com/actions/reference/workflows-and-actions/workflow-syntax
