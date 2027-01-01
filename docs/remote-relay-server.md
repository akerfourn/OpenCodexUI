# Installer le relais OpenCodexUI

Le paquet Debian contient le relais Rust et la page web d’appairage. Il
s’adresse aux serveurs Debian et Ubuntu sous systemd. Le relais démarre à
l’installation et au démarrage du serveur sous un utilisateur dédié.

## Installer le paquet

Le paquet serveur `opencodex-relay_…_amd64.deb` est joint aux nouvelles
[versions d’OpenCodexUI](https://github.com/akerfourn/OpenCodexUI/releases).

Depuis le dossier contenant le paquet, installer le relais et vérifier son
état.

```sh
sudo apt install ./opencodex-relay_0.1.1~alpha.0_amd64.deb
systemctl status opencodex-relay
```

Le relais écoute par défaut sur `http://127.0.0.1:8765`. Créer le premier
compte après le démarrage du service.

```sh
sudo opencodex-relay-admin create-account owner
```

La commande affiche une fois la clé de connexion à la page web. La garder
dans un gestionnaire de mots de passe.

## Accéder au relais depuis un téléphone

Choisir un nom de domaine qui pointe vers le serveur. Publier le relais
avec un reverse proxy HTTPS qui prend en charge les WebSockets. Modifier
`/etc/default/opencodex-relay` pour indiquer l’adresse publique exacte.

```ini
OPENCODEX_RELAY_ORIGIN=https://codex.example.org
OPENCODEX_RELAY_LISTEN=127.0.0.1:8765
```

Le reverse proxy transmet les connexions vers `127.0.0.1:8765`.

### Avec Nginx

Le modèle `/usr/share/doc/opencodex-relay/examples/nginx.conf` configure
le proxy du relais et ses WebSockets. Remplacer `codex.example.org` par
le domaine du relais dans une copie du fichier. Le domaine doit répondre
sur le port 80 public pour la validation HTTP-01.

Depuis le dossier contenant la copie, installer le site et créer
une seule fois son lien dans `sites-enabled`.

```sh
sudo install -m 0644 nginx.conf /etc/nginx/sites-available/opencodex-relay
sudo ln -s /etc/nginx/sites-available/opencodex-relay \
  /etc/nginx/sites-enabled/opencodex-relay
sudo nginx -t && sudo systemctl reload nginx
```

Avant l’installation du certificat, le site retourne 404 en HTTP. Le
plugin Nginx de Certbot ajoute la route de validation, puis configure
HTTPS et la redirection HTTP dans le site. Sur Debian ou Ubuntu,
installer les paquets `certbot` et `python3-certbot-nginx` si nécessaire.

```sh
sudo certbot --nginx --redirect -d codex.example.org
```

### Avec Caddy

Ce bloc suffit si le domaine et les ports 80 et 443 sont accessibles.
Le paquet fournit cet exemple dans
`/usr/share/doc/opencodex-relay/examples/Caddyfile`.

```caddyfile
codex.example.org {
    reverse_proxy 127.0.0.1:8765
}
```

### Vérifier l’accès

Redémarrer le relais après la modification de sa configuration.

```sh
sudo systemctl restart opencodex-relay
```

Ouvrir l’adresse HTTPS depuis le téléphone et utiliser la même adresse dans
**Paramètres → Accès distant** sur OpenCodexUI avec le backend Rust.
Choisir **Obtenir un code**, l’approuver sur le site, puis choisir
**Activer la connexion** sur le poste.

## Mettre à jour le relais

Installer le nouveau paquet avec `apt install ./nom-du-paquet.deb`.
Les réglages dans `/etc/default/opencodex-relay` et la base contenant les
comptes et appairages dans `/var/lib/opencodex-relay/` sont conservés.
Les logs du service sont disponibles avec `journalctl -u opencodex-relay`.

## Produire le paquet

Sur Debian ou Ubuntu, installer Rust avec rustup, Node.js 22 et les outils
de build. Node.js sert à compiler le rendu Markdown embarqué dans le paquet.

```sh
sudo apt install build-essential binutils musl-tools dpkg-dev
```

Depuis le dépôt, installer la cible Rust pour l’architecture de la machine
de build. Par exemple, sur x86-64.

```sh
(cd rust && rustup target add x86_64-unknown-linux-musl)
npm ci --ignore-scripts
./scripts/build-relay-deb.sh
```

Sur ARM64, utiliser la cible `aarch64-unknown-linux-musl`. Pour choisir un
autre compilateur C musl, définir `OPENCODEX_RELAY_MUSL_CC`.
Le script produit le paquet dans `output/`, avec la version du relais et
l’architecture de la machine de build dans son nom. L’exécutable embarque
la page et ses ressources. Le serveur a uniquement besoin du paquet et
de ses dépendances Debian.
