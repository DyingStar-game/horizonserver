# ------------------------ #
# ---- Stage 1: Build ---- #
# ------------------------ #
FROM rust:1.94.1-bookworm AS builder

WORKDIR /build

# Copy the full source tree (both workspaces)
COPY Cargo.toml Cargo.toml
COPY Cargo.lock Cargo.lock
COPY ds_common/ ds_common/
COPY ds_game_server/ ds_game_server/
COPY ds_player_authentication/ ds_player_authentication/
COPY ds_genericprops/ ds_genericprops/
COPY ds_props/ ds_props/
COPY ds_protocol/ ds_protocol/
COPY ds_services/ ds_services/
COPY ds_audio/ ds_audio/
COPY ds_bridge/ ds_bridge/
COPY Horizon/ Horizon/
COPY scripts/ scripts/

# Build the horizon binary from the Horizon workspace
# Same crate versions as the plugins (see Dockerfile.server).
RUN cp Cargo.lock Horizon/Cargo.lock && cd Horizon && cargo build --release

# Build the plugins from the ds_* crates
RUN scripts/build.sh

# -------------------------- #
# ---- Stage 2: Runtime ---- #
# -------------------------- #
FROM ubuntu:24.04

ARG UID=1000
ARG GID=1000
# The registry cache keeps the apt layer below: the workflows pass the ISO week here so the Ubuntu
# security updates are picked up at least once a week.
ARG APT_CACHE_WEEK=none

# Ubuntu 24.04 (glibc 2.39), not 22.04 (2.35): the server and the plugins it loads are built on
# rust:*-bookworm (glibc 2.36) and must not run on an older glibc than they were linked against.
# No dnsutils: ds_game_server resolves the Godot server pool itself (see entrypoint.sh).
RUN echo "apt cache week: ${APT_CACHE_WEEK}" \
    && apt-get update \
    && apt-get upgrade -y \
    && rm -rf /var/lib/apt/lists/*

# 24.04 ships a default `ubuntu` user with UID/GID 1000: remove it so appuser keeps 1000.
RUN if id ubuntu >/dev/null 2>&1; then userdel -r ubuntu; fi \
    && groupadd --gid $GID appgroup \
    && useradd --uid $UID --gid $GID -m appuser

# Create app directory
RUN mkdir -p /app

# Copy plugins built from ds_* crates
COPY --from=builder /build/Horizon/plugins /app/plugins

# Copy config
COPY .docker/production_config.toml /app/config.toml
COPY .docker/plugins.toml /app/plugins.toml

# Copy props definition folder (genericprops)
COPY ds_genericprops/props /app/props
COPY ds_genericprops/startup_items.json /app/startup_items.json

# Copy server binary
COPY --from=builder /build/Horizon/target/release/horizon /app/server

# Copy entrypoint script
COPY .docker/entrypoint.sh /app/entrypoint.sh

# Set permissions for user
RUN chown -R appuser:appgroup /app && chmod +x /app/entrypoint.sh

# Switch to non-privileged user
USER appuser

# Expose the port that the application listens on.
EXPOSE 7040

WORKDIR /app

RUN ls /app/server

ENTRYPOINT [ "/app/entrypoint.sh" ]