#!/usr/bin/env bash
set -euo pipefail

repo_root=$(realpath -- "$(dirname -- "${BASH_SOURCE[0]}")/..")
rust_root="$repo_root/rust"
packaging="$rust_root/relay/packaging/debian"
output_dir="$repo_root/output"
target_dir=$(realpath -m -- "${CARGO_TARGET_DIR:-"$rust_root/target"}")
compiler="${OPENCODEX_RELAY_MUSL_CC:-musl-gcc}"

for tool in cargo "${RUSTC:-rustc}" "$compiler" dpkg dpkg-deb readelf strip npm; do
  if ! command -v "$tool" >/dev/null; then
    printf 'Missing build tool: %s\n' "$tool" >&2
    exit 1
  fi
done

architecture=$(dpkg --print-architecture)
case "$architecture" in
  amd64) target=x86_64-unknown-linux-musl ;;
  arm64) target=aarch64-unknown-linux-musl ;;
  *)
    printf 'Unsupported relay package architecture: %s\n' "$architecture" >&2
    exit 1
    ;;
esac

cd "$rust_root"
rust_libdir=$("${RUSTC:-rustc}" --print target-libdir --target "$target")
if [[ ! -d "$rust_libdir" ]]; then
  printf 'Install the Rust target first with rustup target add %s\n' "$target" >&2
  exit 1
fi

package_id=$(cargo pkgid --locked --package opencodex-relay)
version="${package_id##*#}"
version="${version##*@}"
if [[ "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)-(.+)$ ]]; then
  version="${BASH_REMATCH[1]}~${BASH_REMATCH[2]}"
fi
dpkg --validate-version "$version"

work_dir=$(mktemp -d)
stage="$work_dir/package"
archive=""
trap 'rm -rf -- "$work_dir"; if [[ -n "$archive" ]]; then rm -f -- "$archive"; fi' EXIT
npm --prefix "$repo_root" run build:remote-web -- --outDir "$work_dir/web" >&2

# Embed the browser formatter in the musl binary to retain a single server package.
target_env="${target//-/_}"
env "CC_${target_env}=$compiler" "CARGO_TARGET_${target_env^^}_LINKER=$compiler" \
  "OPENCODEX_RELAY_READER_FORMAT=$work_dir/web/reader-format.js" \
  cargo build --release --locked --package opencodex-relay \
  --target "$target" --target-dir "$target_dir"

executable="$target_dir/$target/release/opencodex-relay"
elf_dynamic=$(readelf --dynamic "$executable")
if [[ "$elf_dynamic" == *'(NEEDED)'* ]]; then
  printf 'The relay executable must be statically linked.\n' >&2
  exit 1
fi

install -d "$stage/DEBIAN"
chmod 0755 "$stage"
sed -e "s/@VERSION@/$version/g" -e "s/@ARCHITECTURE@/$architecture/g" \
  "$packaging/control.in" > "$stage/DEBIAN/control"
install -m 0644 "$packaging/conffiles" "$stage/DEBIAN/conffiles"
for hook in postinst prerm postrm; do
  install -m 0755 "$packaging/$hook" "$stage/DEBIAN/$hook"
done

install -D -m 0755 "$executable" "$stage/usr/bin/opencodex-relay"
strip --strip-unneeded "$stage/usr/bin/opencodex-relay"
install -D -m 0755 "$packaging/admin" "$stage/usr/sbin/opencodex-relay-admin"
install -D -m 0644 "$packaging/relay.service" "$stage/usr/lib/systemd/system/opencodex-relay.service"
install -D -m 0644 "$packaging/sysusers.conf" "$stage/usr/lib/sysusers.d/opencodex-relay.conf"
install -D -m 0644 "$packaging/default.conf" "$stage/etc/default/opencodex-relay"
install -D -m 0644 "$packaging/Caddyfile" "$stage/usr/share/doc/opencodex-relay/examples/Caddyfile"
install -D -m 0644 "$packaging/nginx.conf" "$stage/usr/share/doc/opencodex-relay/examples/nginx.conf"
install -D -m 0644 "$repo_root/docs/remote-relay-server.md" "$stage/usr/share/doc/opencodex-relay/README.md"

mkdir -p "$output_dir"
artifact="$output_dir/opencodex-relay_${version}_${architecture}.deb"
archive=$(mktemp "$output_dir/.opencodex-relay.XXXXXX")
dpkg-deb --root-owner-group -Zxz --build "$stage" "$archive"
chmod 0644 "$archive"
mv -f -- "$archive" "$artifact"
printf '%s\n' "$artifact"
