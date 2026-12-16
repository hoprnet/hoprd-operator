# KubeVirt containerDisk for the GnosisVPNClient virtual machine.
#
# A containerDisk is an OCI image holding a single qcow2 file at /disk/disk.qcow2, owned by the qemu user (uid 107).
# The disk is the stock Ubuntu cloud image with:
#   - a 20G virtual size (the stock image is ~3.5 GB, too small for the gnosisvpn package and its dependencies). The guest grows its
#     root partition and filesystem on first boot (cloud-init growpart); the file is sparse, so the image stays small
#   - the contents of rootfs/ copied in: the install and readiness scripts and the systemd units (see rootfs/)
#   - qemu-guest-agent (the operator talks to the guest through it), jq, curl, nftables and iproute2 installed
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
 && apt-get install -y --no-install-recommends ca-certificates curl qemu-utils libguestfs-tools linux-image-virtual isc-dhcp-client \
 && chmod 0644 /boot/vmlinuz-* \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN set -eux; \
    base="https://cloud-images.ubuntu.com/${UBUNTU_RELEASE}/${UBUNTU_SERIAL}"; \
    img="${UBUNTU_RELEASE}-server-cloudimg-amd64.img"; \
    curl -fsSLO "${base}/${img}"; \
    curl -fsSL "${base}/SHA256SUMS" | grep " \*${img}\$" | sha256sum -c -; \
    mv "${img}" disk.qcow2; \
    qemu-img resize disk.qcow2 "${DISK_SIZE}"

COPY rootfs/ /build/rootfs/

# One virt-customize run: the packages need the network of the appliance, which needs a DHCP client in the builder (isc-dhcp-client).
# Files are copied before the commands that use them.
RUN set -eux; \
    virt-customize -a disk.qcow2 --network \
      --install qemu-guest-agent,jq,curl,ca-certificates,iproute2,nftables \
      --copy-in /build/rootfs/etc:/ \
      --copy-in /build/rootfs/opt:/ \
      --copy-in /build/rootfs/usr:/ \
      --run-command 'chmod 0755 /opt/gnosisvpn/install-tools.sh /usr/local/bin/gnosis_vpn-ready' \
      --run-command 'systemctl enable qemu-guest-agent.service gnosisvpn-console-log.service' \
      --run-command 'systemctl mask apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service update-notifier-download.timer update-notifier-motd.timer update-notifier-download.service update-notifier-motd.service' \
      --run-command 'apt-get clean && rm -rf /var/lib/apt/lists/*' \
      --truncate /etc/machine-id; \
    qemu-img convert -c -O qcow2 disk.qcow2 final.qcow2; \
    qemu-img info final.qcow2

FROM scratch
COPY --from=build --chown=107:107 /build/final.qcow2 /disk/disk.qcow2
