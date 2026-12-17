# syntax=docker/dockerfile:1
# Hub CoTransfert en conteneur : binaire statique (musl), sans root.
#
#   docker build -t cotransfert-hub rust-hub          # depuis la racine du depot
#   docker run -d --name cotransfert-hub --restart unless-stopped --network host \
#     -v /srv/cotransfert:/config -v /srv/sync:/data cotransfert-hub
#
# /config : contient cotransfert.conf (modele : packaging/cotransfert.conf.exemple) ;
#           le hub y ecrit aussi son journal. Monter le DOSSIER, pas le seul fichier.
# /data   : dossiers synchronises ; dans la configuration, root.MonProjet=/data/MonProjet
# Les deux doivent etre accessibles en ecriture a UID:GID (--build-arg UID=... GID=...).
#
# --network host : necessaire a la decouverte automatique (beacon UDP 47778). Sans
# elle, publier -p 47777:47777 et indiquer l'adresse du hub sur le client ; secret=
# est alors obligatoire. Les canaux drime et disque n'ont besoin d'aucun port.

# ---- 1. Compilation --------------------------------------------------------
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

# ---- 2. Execution ----------------------------------------------------------
FROM alpine:3
ARG UID=1000
ARG GID=1000
# tini : le hub n'est pas PID 1, "docker stop" l'arrete tout de suite
RUN apk add --no-cache tini \
 && install -d -o ${UID} -g ${GID} /config /data
COPY --from=build /src/target/release/cotransfert-hub /usr/local/bin/cotransfert-hub
USER ${UID}:${GID}
VOLUME ["/config", "/data"]
EXPOSE 47777/tcp 47778/udp
# API locale, reservee a la boucle locale du conteneur
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD wget -q -O /dev/null http://127.0.0.1:47790/api/status || exit 1
ENTRYPOINT ["/sbin/tini", "--", "cotransfert-hub"]
CMD ["--config", "/config/cotransfert.conf"]
