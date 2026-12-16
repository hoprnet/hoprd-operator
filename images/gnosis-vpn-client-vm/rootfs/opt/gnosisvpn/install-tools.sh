#!/usr/bin/env bash
# Installs the Gnosis VPN client Debian package inside the guest. Run once on first boot by gnosisvpn-install.service, which the operator's
# cloud-init starts after it has written install.env and the identity files. It is baked into the VM image (images/gnosis-vpn-client-vm).
#
# The inputs are read from /etc/gnosisvpn/install.env, written by the operator with validated values:
#   GNOSISVPN_USER            user that runs the client (the client refuses root)
#   GNOSISVPN_VERSION         `snapshot`, `experimental`, a release (e.g. 1.3.0) or a pre-release build (e.g. 1.4.2+commit.1234f3e)
#   GNOSISVPN_NETWORK         network of the identity, also the name of the folders of the client state
#   GNOSISVPN_HOPR_BLOKLI_URL optional, URL of blokli. Empty keeps the package default
#   GNOSISVPN_LOG_LEVEL       optional, RUST_LOG of the client. Empty keeps the package default
#
# Output goes to /var/log/gnosisvpn/gnosisvpn-install.log and, because the unit uses StandardOutput=journal+console, to the serial console that KubeVirt exposes as the virt-launcher pod logs.
set -euo pipefail
export HOME=/root

STATE_DIR=/var/lib/gnosisvpn
# The log directory of the package, which does not exist yet. It is kept when the package is removed and has the same 0755 mode as its unit creates
mkdir -p "$STATE_DIR" /var/log/gnosisvpn
exec > >(tee -a /var/log/gnosisvpn/gnosisvpn-install.log) 2>&1

log() {
    echo "[install-tools] $*"
}

on_error() {
    log "Installation failed at line $1"
    touch "$STATE_DIR/install.failed"
}
trap 'on_error $LINENO' ERR

# Retries a transient network failure a few times with a short backoff, so a single flaky download
# does not abort the whole script (set -e) and leave the later steps un-run.
retry() {
    local attempts=5
    local delay=5
    local n=1
    until "$@"; do
        if (( n >= attempts )); then
            log "Command failed after ${attempts} attempts: $*"
            return 1
        fi
        log "Command failed (attempt ${n}/${attempts}), retrying in ${delay}s: $*"
        sleep "$delay"
        n=$((n + 1))
    done
}

# Reads the inputs written by the operator. The variables are exported: the installation of the package reads some of them.
load_inputs() {
    # -r: true when the file exists and can be read. Without it `source` would fail with a generic "No such file or directory"; this says why
    if [ ! -r /etc/gnosisvpn/install.env ]; then
        log "/etc/gnosisvpn/install.env is missing: the operator did not provide the installation inputs"
        return 1
    fi
    set -a
    # shellcheck source=/dev/null
    source /etc/gnosisvpn/install.env
    set +a
    : "${GNOSISVPN_USER:?}" "${GNOSISVPN_VERSION:?}" "${GNOSISVPN_NETWORK:?}"
}

# The identity files are written by cloud-init (write_files) as root-owned parent folders: the tree must be private to the client user.
set_permissions() {
    log "Giving ${GNOSISVPN_USER} its identity tree"
    mkdir -p "/home/${GNOSISVPN_USER}/.cache/gnosisvpn"
    chown -R "${GNOSISVPN_USER}:${GNOSISVPN_USER}" "/home/${GNOSISVPN_USER}/.local" "/home/${GNOSISVPN_USER}/.cache"
    # u=rwX,go= gives dirs 0700 and files 0600 in one pass.
    chmod -R u=rwX,go= "/home/${GNOSISVPN_USER}/.local/share/gnosisvpn" "/home/${GNOSISVPN_USER}/.cache/gnosisvpn"
}

# The identity must be in place before the package is installed: its postinstall starts the client, and a client that finds no
# hopr.id/hopr.pass creates its own and keeps running with a different configuration. Fail here instead of installing.
require_identity() {
    local dir="/home/${GNOSISVPN_USER}/.local/share/gnosisvpn/networks/${GNOSISVPN_NETWORK}"
    local file
    for file in hopr.id hopr.pass; do
        if [ ! -s "${dir}/${file}" ]; then
            log "${dir}/${file} is missing or empty: refusing to install the client without its identity"
            return 1
        fi
    done
    log "Identity found in ${dir}"
}

# The .deb files are published in a public Artifact Registry, so plain curl is enough (no gcloud, no login).
GAR_API="https://artifactregistry.googleapis.com"
GAR_REPO="projects/gnosisvpn-production/locations/europe-west3/repositories/rust-binaries"

# Finds the .deb for GNOSISVPN_VERSION in the registry and sets download_url and registry_sha256.
# The registry writes pre-release versions with a '+' (1.4.2+pr.1234), so 1.4.2-pr.1234 is accepted as well.
resolve_from_registry() {
    local version="$GNOSISVPN_VERSION"
    version="${version/-pr./+pr.}"
    version="${version/-commit./+commit.}"

    # List the files of that version and keep the first amd64 .deb. Each file looks like:
    # {"name":".../files/gnosis_vpn:1.4.2:gnosisvpn_1.4.2_amd64.deb","hashes":[{"type":"SHA256","value":"<base64>"}],...}
    local files file
    files=$(retry curl -fsSG "${GAR_API}/v1/${GAR_REPO}/files" \
        --data-urlencode "filter=owner=\"${GAR_REPO}/packages/gnosis_vpn/versions/${version}\"" \
        --data-urlencode "pageSize=100")
    file=$(jq -c '[.files[]? | select(.name | endswith("_amd64.deb"))] | first // empty' <<<"$files")
    if [ -z "$file" ]; then
        log "No amd64 .deb found for version ${version} in the Artifact Registry. Only published builds can be installed."
        return 1
    fi

    # The file id is the part of the name after "/files/". It has ':' in it, so it must be URL-encoded in the download URL.
    local file_id file_id_encoded
    file_id=$(jq -r '.name | split("/files/")[1]' <<<"$file")
    # jq as URL encoder: gnosis_vpn:1.4.2:gnosisvpn_1.4.2_amd64.deb -> gnosis_vpn%3A1.4.2%3Agnosisvpn_1.4.2_amd64.deb
    file_id_encoded=$(jq -rn --arg id "$file_id" '$id | @uri')
    download_url="${GAR_API}/download/v1/${GAR_REPO}/files/${file_id_encoded}:download?alt=media"

    # The registry gives the SHA256 in base64, sha256sum wants hex.
    registry_sha256=$(jq -r '.hashes[] | select(.type == "SHA256") | .value' <<<"$file" | base64 -d | od -An -vtx1 | tr -d ' \n')

    log "Found ${file_id} in the Artifact Registry"
}

download_package() {
    local deb_path="$1"
    local manifest_url="https://download.gnosisvpn.io/manifests/linux-amd64.json"
    local version
    download_url=""
    registry_sha256=""
    case "$GNOSISVPN_VERSION" in
        snapshot|experimental)
            log "Resolving the latest ${GNOSISVPN_VERSION} build..."
            download_url=$(retry curl -fsSL "$manifest_url" | jq -r ".channels.${GNOSISVPN_VERSION}.download_url")
            version=$(retry curl -fsSL "$manifest_url" | jq -r ".channels.${GNOSISVPN_VERSION}.version")
            log "Downloading ${GNOSISVPN_VERSION} build ${version}..."
            ;;
        *)
            resolve_from_registry
            version="$GNOSISVPN_VERSION"
            log "Downloading gnosisvpn ${version}..."
            ;;
    esac
    retry curl -fsSL "$download_url" -o "$deb_path"
    echo "$version" > "$STATE_DIR/client_version.txt"
    if [ -n "$registry_sha256" ]; then
        echo "${registry_sha256}  ${deb_path}" | sha256sum -c --status
        log "sha256 of the package verified against the registry"
    fi
}

# The package already ships the service unit and the defaults (gnosisvpn.env), and reads /etc/gnosisvpn/gnosisvpn-dynamic.env after them: the
# postinstall writes the blokli URL there, so the log level goes there too. It is written after the installation, which can rewrite the file.
set_log_level() {
    local dynamic_env=/etc/gnosisvpn/gnosisvpn-dynamic.env
    [ -n "${GNOSISVPN_LOG_LEVEL:-}" ] || return 0
    touch "$dynamic_env"
    sed -i '/^RUST_LOG=/d' "$dynamic_env"
    echo "RUST_LOG=${GNOSISVPN_LOG_LEVEL}" >> "$dynamic_env"
    chmod 644 "$dynamic_env"
    chown root:root "$dynamic_env"
    log "Log level of the client: ${GNOSISVPN_LOG_LEVEL}"
}

# Optional memory limit of the client service (e.g. 2G), as a systemd drop-in so the package's own unit is not touched.
set_memory_limit() {
    [ -n "${GNOSISVPN_CLIENT_MEMORY_MAX:-}" ] || return 0
    mkdir -p /etc/systemd/system/gnosisvpn.service.d
    printf '[Service]\nMemoryMax=%s\nOOMPolicy=stop\n' "$GNOSISVPN_CLIENT_MEMORY_MAX" > /etc/systemd/system/gnosisvpn.service.d/memory.conf
    log "Memory limit of the client: ${GNOSISVPN_CLIENT_MEMORY_MAX}"
}

# One time action of the bootstrap: starts the client application (it only bootstraps it, it does not connect to any destination).
# The client stops by itself after an hour without any interaction. The worker runs as whoever sends the command and the client refuses root.
# The daemon needs a moment to answer after it is restarted, so it is retried for up to 5 minutes.
start_client() {
    log "Starting the client..."
    timeout 300 bash -c "until runuser -u '${GNOSISVPN_USER}' -- /usr/bin/gnosis_vpn-ctl start-client 1h; do sleep 5; done"
}

install_gnosisvpn_client() {
    local deb_path="/tmp/gnosisvpn.deb"
    download_package "$deb_path"

    log "Installing gnosisvpn package..."
    export GNOSISVPN_NETWORK
    if [ -n "${GNOSISVPN_HOPR_BLOKLI_URL:-}" ]; then
        export GNOSISVPN_HOPR_BLOKLI_URL
    else
        unset GNOSISVPN_HOPR_BLOKLI_URL
    fi
    # The image ships without package lists (smaller image), and the package pulls in its dependencies from the Ubuntu archive.
    retry apt-get update
    # Waits for the dpkg lock instead of failing if another apt process holds it.
    retry apt-get install -y -o DPkg::Lock::Timeout=120 "$deb_path"
    rm -f "$deb_path"

    # The log level and the memory limit only take effect after a restart
    set_log_level
    set_memory_limit
    systemctl daemon-reload
    systemctl restart gnosisvpn.service
    start_client
    log "gnosisvpn client installed and started"
}

# The registry only has amd64 packages.
check_architecture() {
    if [ "$(dpkg --print-architecture)" != "amd64" ]; then
        log "The Gnosis VPN client package is only published for amd64"
        return 1
    fi
}

main() {
    load_inputs
    check_architecture
    set_permissions
    require_identity
    install_gnosisvpn_client
    touch "$STATE_DIR/install.done"
    log "Installation finished"
}

main
