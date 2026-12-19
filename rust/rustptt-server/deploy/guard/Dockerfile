FROM debian:trixie-slim

LABEL org.opencontainers.image.source="https://github.com/sam0324sam/RustPTT-Server"

ARG ALIYUN_CLI_VERSION=3.7.0
ARG ALIYUN_CLI_SHA256=cd58a8a081402a56503fabae97060687f282e131b2511d69125c01ba7d8a2dca

RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 openssh-client ca-certificates curl \
 && curl -fsSL -o /tmp/aliyun.tgz \
      "https://github.com/aliyun/aliyun-cli/releases/download/v${ALIYUN_CLI_VERSION}/aliyun-cli-linux-${ALIYUN_CLI_VERSION}-amd64.tgz" \
 && echo "${ALIYUN_CLI_SHA256}  /tmp/aliyun.tgz" | sha256sum -c - \
 && tar -xzf /tmp/aliyun.tgz -C /usr/local/bin aliyun \
 && rm /tmp/aliyun.tgz \
 && apt-get purge -y --auto-remove curl \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd -g 1000 guard \
 && useradd -m -u 1000 -g 1000 -d /home/guard -s /usr/sbin/nologin guard

COPY rustptt_guard /opt/rustptt-guard/rustptt_guard
COPY rustptt-guard /usr/local/bin/rustptt-guard
RUN chmod 0755 /usr/local/bin/rustptt-guard

ENV PYTHONPATH=/opt/rustptt-guard \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    HOME=/home/guard

USER guard
WORKDIR /home/guard

HEALTHCHECK --interval=60s --timeout=10s --start-period=5m --retries=2 \
  CMD ["python3", "-c", "import os,sys,time; p='/data/heartbeat'; sys.exit(0 if time.time()-os.path.getmtime(p) < 180 else 1)"]

ENTRYPOINT ["rustptt-guard"]
CMD ["watch"]
