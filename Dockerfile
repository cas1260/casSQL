# ==============================================================================
# casSQL — Multi-stage Dockerfile (Linux x64 / ARM64)
# ==============================================================================

# Etapa 1: Compilação release dos binários `cassql` e `cassql-cli`
FROM rust:bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/cassql

# Copia apenas manifestos, documentação referenciada e código-fonte do workspace
COPY Cargo.toml Cargo.lock README.md LICENSE ./
COPY crates ./crates
COPY tools ./tools
COPY install ./install
# casStudio e membro do workspace: precisa estar presente para o cargo resolver o workspace.
COPY casStudio ./casStudio

RUN cargo build --release --locked -p cassql-server -p cassql-cli

# Etapa 2: Imagem enxuta de runtime executada com usuário sem privilégios
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system cassql \
    && useradd --system --gid cassql --home-dir /var/lib/cassql --shell /usr/sbin/nologin cassql \
    && mkdir -p /var/lib/cassql /var/log/cassql \
    && chown -R cassql:cassql /var/lib/cassql /var/log/cassql

COPY --from=builder /usr/src/cassql/target/release/cassql /usr/local/bin/cassql
COPY --from=builder /usr/src/cassql/target/release/cassql-cli /usr/local/bin/cassql-cli

USER cassql

VOLUME /var/lib/cassql

EXPOSE 1433

# Só confere se a porta aceita conexão: não precisa da senha e vale também com TLS.
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/1433"]

ENTRYPOINT ["cassql"]
CMD ["--data-dir", "/var/lib/cassql", "--log-dir", "/var/log/cassql", "--listen", "0.0.0.0", "--port", "1433"]
