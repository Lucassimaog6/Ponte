#!/bin/sh
# Instala ou atualiza o Ponte (ponte + ponte-gui) a partir do último release.
#
#   curl -fsSL https://raw.githubusercontent.com/Lucassimaog6/Ponte/main/install.sh | sh
#
# Binários compilados para Arch/CachyOS. Vão para ~/.local/bin; o atalho
# "Ponte" é criado no menu de aplicativos. PONTE_VERSION=v0.2.0 fixa uma versão.
set -eu

repo="Lucassimaog6/Ponte"
bindir="${PONTE_BIN_DIR:-$HOME/.local/bin}"
version="${PONTE_VERSION:-latest}"
deps="ffmpeg sdl3 libpipewire opus gtk4 libadwaita"

if [ "$(uname -m)" != "x86_64" ]; then
    echo "Só há binários para x86_64. Compile com: cargo install --git https://github.com/$repo ponte-cli ponte-gui" >&2
    exit 1
fi

if command -v pacman >/dev/null 2>&1; then
    # shellcheck disable=SC2086
    missing=$(pacman -T $deps || true)
    if [ -n "$missing" ]; then
        echo "Instalando dependências: $missing"
        # shellcheck disable=SC2086
        sudo pacman -S --needed --noconfirm $missing
    fi
else
    echo "Aviso: os binários são para Arch/CachyOS; precisam de: $deps" >&2
fi

if [ "$version" = latest ]; then
    url="https://github.com/$repo/releases/latest/download/ponte-x86_64-linux.tar.gz"
else
    url="https://github.com/$repo/releases/download/$version/ponte-x86_64-linux.tar.gz"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Baixando $url"
curl -fsSL "$url" -o "$tmp/ponte.tar.gz"
curl -fsSL "$url.sha256" -o "$tmp/ponte.tar.gz.sha256"
(cd "$tmp" && sed 's/ponte-x86_64-linux.tar.gz/ponte.tar.gz/' ponte.tar.gz.sha256 | sha256sum -c --quiet -)
tar -xzf "$tmp/ponte.tar.gz" -C "$tmp"

mkdir -p "$bindir"
install -m755 "$tmp/ponte/ponte" "$tmp/ponte/ponte-gui" "$bindir/"
RUST_LOG=warn "$bindir/ponte-gui" --install-desktop >/dev/null

# Serviço do host (opcional): atualiza a unidade se já estiver instalada.
unit="$HOME/.config/systemd/user/ponte-host.service"
if [ -f "$unit" ]; then
    sed "s|%h/.local/bin/ponte|$bindir/ponte|" "$tmp/ponte/ponte-host.service" > "$unit"
    systemctl --user daemon-reload
    systemctl --user try-restart ponte-host.service || true
fi

echo "Ponte $(cat "$tmp/ponte/VERSION") instalado em $bindir."
case ":$PATH:" in
    *":$bindir:"*) ;;
    *) echo "Aviso: $bindir não está no PATH." ;;
esac
echo "Abra \"Ponte\" no menu de aplicativos, ou rode: ponte --help"
