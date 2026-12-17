FROM rust:1.90-bookworm AS prep
COPY ssync-server.orig /tmp/orig
RUN set -eu; mkdir -p /r /hc/lib; \
    cp /tmp/orig /r/stripped && strip --strip-all /r/stripped; \
    { sha256sum /tmp/orig /r/stripped; ls -l /tmp/orig /r/stripped; \
      echo "== NEEDED orig"; readelf -d /tmp/orig | grep -E 'NEEDED|RPATH|RUNPATH'; \
      echo "== NEEDED stripped"; readelf -d /r/stripped | grep -E 'NEEDED|RPATH|RUNPATH'; \
      echo "== build-id"; readelf -n /tmp/orig | grep Build; readelf -n /r/stripped | grep Build; \
      echo "== PT_LOAD/interp orig"; readelf -lW /tmp/orig | grep -E 'LOAD|INTERP|GNU_STACK|GNU_RELRO'; \
      echo "== PT_LOAD/interp stripped"; readelf -lW /r/stripped | grep -E 'LOAD|INTERP|GNU_STACK|GNU_RELRO'; \
    } > /r/report.txt 2>&1; \
    for s in $(readelf -SW /r/stripped | sed -n 's/.*\] \(\.[^ ]*\) .*/\1/p'); do \
      case "$s" in .shstrtab) continue;; esac; \
      a=$(readelf -SW /r/stripped | grep -F " $s " | head -1); \
      objcopy -O binary --only-section=$s /tmp/orig /tmp/a.bin; objcopy -O binary --only-section=$s /r/stripped /tmp/b.bin; \
      if cmp -s /tmp/a.bin /tmp/b.bin; then echo "SECTION $s identical" >> /r/report.txt; else echo "SECTION $s DIFFERS" >> /r/report.txt; fi; \
    done; \
    ! grep -q DIFFERS /r/report.txt; \
    ldd /r/stripped >> /r/report.txt; \
    cp /usr/bin/curl /hc/curl; \
    ldd /usr/bin/curl | awk '/=> \//{print $3}' | grep -vE '/(libc|libm|libdl|libpthread|librt|libresolv|libgcc_s)\.so' | while read l; do cp -L "$l" /hc/lib/; done; \
    ls /hc/lib > /r/hc-libs.txt

FROM scratch AS report
COPY --from=prep /r/ /

FROM debian:bookworm-slim
RUN groupadd --gid 10001 ssync && useradd --uid 10001 --gid ssync --no-create-home --shell /usr/sbin/nologin ssync \
    && mkdir /data && chown ssync:ssync /data
COPY --from=prep /r/stripped /usr/local/bin/ssync-server
COPY --from=prep /hc /opt/hc
USER 10001:10001
ENV SSYNC_DATA_DIR=/data SSYNC_LISTEN=0.0.0.0:8787
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=30m --retries=3 CMD LD_LIBRARY_PATH=/opt/hc/lib /opt/hc/curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/ssync-server"]
