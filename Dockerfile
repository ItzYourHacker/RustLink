FROM rust:1-alpine AS build
RUN apk add --no-cache build-base cmake linux-headers perl
WORKDIR /build
COPY . .
RUN cargo build --release --locked && cp target/release/rustlink /rustlink

FROM alpine:3
RUN apk add --no-cache ca-certificates && adduser -D -h /data rustlink
COPY --from=build /rustlink /usr/local/bin/rustlink
USER rustlink
WORKDIR /data
EXPOSE 2333
CMD ["rustlink"]
