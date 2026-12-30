FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p kurouter-server --bin kurouter

FROM debian:trixie-slim
# Python runs the channel plugins, tini collects the processes they leave behind.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates python3 tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home kurouter \
    && install -d -m 700 -o kurouter -g kurouter /data
COPY --from=build /src/target/release/kurouter /usr/local/bin/kurouter
COPY LICENSE assets/BRANDS.md assets/FONT-LICENSE.txt /usr/share/doc/kurouter/
ENV KUROUTER_DATA_DIR=/data KUROUTER_LISTEN=0.0.0.0
USER kurouter
WORKDIR /home/kurouter
VOLUME /data
EXPOSE 8317 8318
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s CMD ["python3", "-c", "import urllib.request as u; u.build_opener(u.ProxyHandler({})).open('http://127.0.0.1:' + open('/data/manager.port').read() + '/manage/login', timeout=4)"]
ENTRYPOINT ["tini", "--", "kurouter"]
CMD ["run"]
