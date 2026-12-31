# Essayer le relais d’OpenCodexUI

Le relais Rust héberge la page d’appairage et indique quels postes sont en
ligne. Ce premier parcours permet d’activer ou de révoquer un poste depuis
un compte hébergé sur le relais.

Pour un serveur Debian ou Ubuntu, voir le
[guide d’installation du paquet](remote-relay-server.md).

## Tester sur le même poste

Depuis la racine du dépôt, créer un compte dans une base de test et lancer
le relais.

```sh
mkdir -p output
cargo run --manifest-path rust/Cargo.toml --locked -p opencodex-relay -- \
  create-account output/relay.sqlite owner
cargo run --manifest-path rust/Cargo.toml --locked -p opencodex-relay -- \
  serve output/relay.sqlite http://127.0.0.1:8765 127.0.0.1:8765
```

La commande de création affiche la clé d’accès du compte. Conserver cette
clé pour se connecter à la page `http://127.0.0.1:8765`.

1. Lancer OpenCodexUI avec le backend Rust. Dans **Paramètres → Accès
   distant**, saisir l’adresse du relais et le nom du poste, puis choisir
   **Obtenir un code**.
2. Se connecter au site avec le compte créé, saisir le code et approuver
   le nom du poste affiché.
3. Vérifier le compte approuvé dans OpenCodexUI et choisir **Activer la
   connexion**. Le poste passe en ligne sur la page du relais. L’option
   **Se connecter au lancement d’OpenCodexUI** est décochée par défaut.
4. Choisir **Révoquer** sur le site. Le poste disparaît de la liste et sa
   connexion se ferme. Il peut aussi révoquer son appairage depuis les
   paramètres d’OpenCodexUI.

## Ouvrir la page depuis un téléphone

Publier le relais derrière un reverse proxy HTTPS qui prend en charge les
WebSockets. Le serveur Rust continue d’écouter sur la boucle locale.
Fournir au serveur l’origine HTTPS visible par le navigateur et utiliser
cette même adresse dans OpenCodexUI.

```sh
cargo run --manifest-path rust/Cargo.toml --locked -p opencodex-relay -- \
  serve output/relay.sqlite https://codex.example.org 127.0.0.1:8765
```

La base du relais contient les comptes, les sessions et les appairages.
Elle conserve les empreintes des clés et des jetons. La présence des postes
repose sur leurs connexions WebSocket en mémoire. Le daemon conserve sa
clé dans le profil local, dans un fichier réservé au propriétaire sur
Unix et protégé par DPAPI sur Windows.

La lecture et l’envoi de messages relèvent du prochain incrément du
[plan du mode distant](remote-mode-plan.md).
