# Image d'outils de `ruche debug` : shell, réseau, DNS.
# Recette seulement : Ruche ne publie pas cette image (paquets GPL). À
# construire chez vous, à pousser dans votre registre, puis à déclarer par son
# empreinte dans la policy : [debug] outils = "registre/debug@sha256:…".
FROM docker.io/library/alpine:3.23
RUN apk add --no-cache bash bind-tools curl iproute2 less lsof netcat-openbsd
CMD ["/bin/bash", "-l"]
