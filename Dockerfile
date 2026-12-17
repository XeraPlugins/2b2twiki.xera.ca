FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/wiki /usr/local/bin/wiki
ENV WIKI_DATA=/data WIKI_BIND=0.0.0.0:8080
VOLUME /data
EXPOSE 8080
CMD ["wiki", "serve"]
