# Essayer le relais d’OpenCodexUI

Le relais Rust héberge la page d’appairage, indique quels postes sont en
ligne et permet de consulter les conversations partagées depuis un compte
hébergé sur le relais.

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
4. Dans **Accès distant**, le mode par défaut **Uniquement les projets
   validés** demande une validation par projet. Ouvrir **… → Options du
   projet** depuis la liste d’accueil ou depuis l’en-tête du projet, puis
   activer **Partager ce projet à distance**. En mode **Tous les projets
   sauf les exclus**, les nouveaux projets avec une source sont aussi
   partagés automatiquement. La même fenêtre permet d’exclure un projet.
   Chaque mode conserve ses choix.
5. Depuis le site, ouvrir **Conversations** sur le poste, puis choisir le
   projet et une conversation. La liste présente les conversations indexées
   sur le poste et l’historique se charge par pages.
6. Lancer une réponse sur le poste, puis ouvrir le même chat sur le site.
   La page affiche les résumés, les commentaires et les activités dans
   des blocs repliables. Les précisions envoyées pendant le tour séparent
   les blocs, et la réponse finale reste visible. La barre avec le bouton
   **Retour** reste à l'écran pendant le défilement.
   Après un rechargement, l’adresse permet de rouvrir la même conversation.
7. Choisir **Révoquer** sur le site. Le poste disparaît de la liste et sa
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

Le parcours est en lecture seule. Les nouvelles activités et la distinction
entre commentaire et réponse finale sont fournies par le daemon mis à
jour. Le web affiche le type d'activité et le texte du plan quand il est
disponible. Pour les commandes, l'option **Partager les détails des
commandes** dans **Accès distant** est désactivée par défaut. Elle autorise
le compte appairé à lire, à la demande dans les conversations partagées,
la commande, son dossier de travail, sa sortie, son code de retour et sa
durée quand Codex les fournit. La sortie peut contenir des données sensibles.
Les chemins s'affichent sous forme de texte. Pour une sortie longue, le
lecteur affiche les derniers 256 Kio.

Les diffs, les pièces jointes et les autres détails interactifs des outils
restent dans l'application locale. Le web signale les approbations en
attente, qui se traitent sur le poste.
L'envoi relève du prochain incrément du [plan du mode distant](remote-mode-plan.md).

Un build Cargo seul affiche le texte brut. Le paquet `.deb` embarque le
rendu Markdown commun au desktop et au web.
