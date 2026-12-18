# A stand-in for the Debian 13 VPS: systemd as PID 1 and sshd, nothing else preinstalled
# (no nftables), so install.sh runs exactly as on a fresh cloud image.
FROM debian:trixie
ENV container=docker
RUN apt-get update \
    && apt-get install -y --no-install-recommends systemd systemd-sysv openssh-server iproute2 procps \
    && rm -rf /var/lib/apt/lists/* \
    && systemctl enable ssh \
    && install -d -m 0700 /root/.ssh
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
