# Image d'outils de traçage : strace, gdb, perf. Pour une copie traçable
# (`ruche debug <service> --copie`) ou une instance réelle avec une clé.
# Recette seulement, voir outils/debug/Dockerfile. Policy : [debug] outils_trace.
FROM docker.io/library/alpine:3.23
RUN apk add --no-cache bash curl gdb iproute2 less lsof perf strace
CMD ["/bin/bash", "-l"]
