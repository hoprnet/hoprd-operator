# KubeVirt containerDisk for the GnosisVPNClient virtual machine.
#
# A containerDisk is an OCI image holding a single qcow2 file at /disk/disk.qcow2, owned by the qemu user (uid 107).
# The disk is the stock Ubuntu cloud image with:
#   - a 20G virtual size, with the root partition and filesystem already grown at build time (the stock image is ~3.5 GB, too small for
#     the gnosisvpn package and its dependencies, which are baked in); the file is sparse, so the image stays small
#   - the contents of rootfs/ copied in: /opt/gnosisvpn/gvpn-vm, the single entrypoint of the guest (download, install, warmup, checkout, test)
#   - qemu-guest-agent (the operator talks to the guest through it), git, jq, curl, nftables and iproute2 installed
# The operator only provides the data of each client at boot (cloud-init): the installation inputs and the identity.
#
# Building needs libguestfs, which boots a small appliance with QEMU. It works without KVM, but slowly (minutes).
# Build:  docker build --platform linux/amd64 -t <registry>/gnosis-vpn-client-vm:<tag> images/gnosis-vpn-client-vm
FROM ubuntu:24.04 AS build

# "current" always resolves to the latest Ubuntu build. Pass a dated serial (e.g. 20261201) to pin a build;
# the image is verified against SHA256SUMS.
ARG UBUNTU_RELEASE=noble
ARG UBUNTU_SERIAL=current
ARG DISK_SIZE=20G

ENV DEBIAN_FRONTEND=noninteractive \
    LIBGUESTFS_BACKEND=direct \
    LIBGUESTFS_MEMSIZE=1024

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl jq qemu-utils libguestfs-tools linux-image-virtual isc-dhcp-client \
 && chmod 0644 /boot/vmlinuz-* \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN set -eux; \
    base="https://cloud-images.ubuntu.com/${UBUNTU_RELEASE}/${UBUNTU_SERIAL}"; \
    img="${UBUNTU_RELEASE}-server-cloudimg-amd64.img"; \
    curl -fsSLO "${base}/${img}"; \
    curl -fsSL "${base}/SHA256SUMS" | grep " \*${img}\$" | sha256sum -c -; \
    mv "${img}" disk.qcow2; \
    qemu-img resize disk.qcow2 "${DISK_SIZE}"; \
    # The root partition is the last one. It is grown in place (same start, so the bootloader keeps working), and then its filesystem.
    # virt-resize moves the partitions and the image did not boot.
    printf '%s\n' run 'part-expand-gpt /dev/sda' 'debug sh "parted -s /dev/sda resizepart 1 100%"' 'e2fsck-f /dev/sda1' 'resize2fs /dev/sda1' | guestfish -a disk.qcow2

# The packages that the Gnosis VPN client pulls in (GTK, WebKit, GStreamer, ...) and nix are downloaded here, not at the first boot of each VM.
# The list is what apt would install for the latest snapshot build on this Ubuntu release (the builder and the disk are both noble).
# A dependency that a later build adds is still installed at boot (gvpn-vm updates the package lists if the install fails).
RUN set -eux; \
    apt-get update; \
    url=$(curl -fsSL https://download.gnosisvpn.io/manifests/linux-amd64.json | jq -r '.channels.snapshot.download_url'); \
    curl -fsSL "$url" -o /build/gnosisvpn.deb; \
    { apt-get install -s /build/gnosisvpn.deb nix-setup-systemd | sed -n 's/^Inst \([^ ]*\) .*/\1/p' | grep -vx gnosisvpn; \
      printf '%s\n' qemu-guest-agent git jq curl ca-certificates iproute2 nftables; } | sort -u > /build/packages.txt; \
    wc -l /build/packages.txt; \
    rm -rf /var/lib/apt/lists/* /build/gnosisvpn.deb

COPY rootfs/ /build/rootfs/

# One virt-customize run: the packages need the network of the appliance, which needs a DHCP client in the builder (isc-dhcp-client).
# Files are copied before the commands that use them.
RUN set -eux; \
    virt-customize -a disk.qcow2 --network \
      --install "$(paste -sd, /build/packages.txt)" \
      --copy-in /build/rootfs/etc:/ \
      --copy-in /build/rootfs/opt:/ \
      --run-command 'chmod 0755 /opt/gnosisvpn/gvpn-vm' \
      --run-command 'systemctl enable qemu-guest-agent.service' \
      --run-command 'systemctl mask apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service update-notifier-download.timer update-notifier-motd.timer update-notifier-download.service update-notifier-motd.service' \
      --run-command 'apt-get clean' \
      --truncate /etc/machine-id; \
    qemu-img convert -c -O qcow2 disk.qcow2 final.qcow2; \
    qemu-img info final.qcow2

FROM scratch
COPY --from=build --chown=107:107 /build/final.qcow2 /disk/disk.qcow2
