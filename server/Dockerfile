# Imagem do ponte-server. Build a partir da raiz do repositório:
#   podman build -f server/Dockerfile -t ponte-server .
FROM docker.io/library/rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p ponte-server

FROM docker.io/library/debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/ponte-server /usr/local/bin/ponte-server
ENV PONTE_LISTEN=0.0.0.0:8080 PONTE_SERVER_KEY_FILE=/data/server.key
VOLUME /data
EXPOSE 8080
CMD ["ponte-server"]
