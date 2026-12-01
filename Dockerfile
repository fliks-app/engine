FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db AS vobsub-ocr-build
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential pkg-config clang libclang-dev \
    libtesseract-dev libleptonica-dev \
  && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.0 \
  && . "$HOME/.cargo/env" \
  && cargo install subtile-ocr --version 0.2.6 --locked --root /opt/subtile-ocr \
  && rm -rf /var/lib/apt/lists/* "$HOME/.cargo/registry" "$HOME/.rustup"

# Speech recogniser of the `Align` job (MIT), with the Vulkan backend (a GPU when the host passes one,
# else the CPU). A generic build for the architecture: the image runs on whatever CPU the host has,
# so no `-march=native`; amd64 takes x86-64-v3 (AVX2, FMA, F16C).
FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db AS whisper-build
ARG TARGETARCH
ARG WHISPER_CPP_VERSION=v1.9.5
ARG WHISPER_CPP_SHA256=ff1a9053feb509ff9d7729703355541ae9690073a6b1c40eb692c962e0dc1720
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential cmake libvulkan-dev glslc spirv-headers \
  && curl -fsSL -o /tmp/whisper.tar.gz "https://github.com/ggml-org/whisper.cpp/archive/refs/tags/${WHISPER_CPP_VERSION}.tar.gz" \
  && echo "${WHISPER_CPP_SHA256}  /tmp/whisper.tar.gz" | sha256sum -c - \
  && mkdir /src && tar -xzf /tmp/whisper.tar.gz -C /src --strip-components=1 \
  && cd /src \
  && ISA=""; if [ "$TARGETARCH" = "amd64" ]; then ISA="-DGGML_AVX=ON -DGGML_AVX2=ON -DGGML_FMA=ON -DGGML_F16C=ON"; fi \
  && cmake -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DGGML_VULKAN=ON \
       -DWHISPER_BUILD_TESTS=OFF -DWHISPER_BUILD_EXAMPLES=ON $ISA \
  && cmake --build build -j"$(nproc)" --target whisper-cli \
  && strip build/bin/whisper-cli \
  && install -D -m 644 LICENSE /licenses/whisper.cpp/copyright

# An ffmpeg with the `rubberband` filter (key changes): jellyfin-ffmpeg is built without it. Same
# release as the main one; only the audio side matters, so nothing but opus is linked in.
FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db AS pitch-ffmpeg-build
ARG FFMPEG_VERSION=8.1.3
ARG FFMPEG_SHA256=09f990289327d3ebfedf4fc15cae3f884a65dab7a5aac7bbb5b01ff83900efd9
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential pkg-config nasm librubberband-dev libopus-dev \
  && curl -fsSL -o /tmp/ffmpeg.tar.gz "https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n${FFMPEG_VERSION}.tar.gz" \
  && echo "${FFMPEG_SHA256}  /tmp/ffmpeg.tar.gz" | sha256sum -c - \
  && mkdir /src && tar -xzf /tmp/ffmpeg.tar.gz -C /src --strip-components=1 \
  && cd /src \
  && ./configure --disable-autodetect --disable-doc --disable-debug --disable-ffplay --disable-ffprobe \
       --disable-network --enable-gpl --enable-librubberband --enable-libopus \
  && make -j"$(nproc)" ffmpeg \
  && strip ffmpeg \
  && install -D -m 644 COPYING.GPLv3 /licenses/ffmpeg-pitch/COPYING.GPLv3 \
  && RB="$(dpkg-query -W -f='${Version}' librubberband-dev)" \
  && printf '%s\n' \
     "ffmpeg-pitch is FFmpeg ${FFMPEG_VERSION} built with --enable-gpl --enable-librubberband --enable-libopus, under the GNU GPL v3 (COPYING.GPLv3)." \
     "FFmpeg source: https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n${FFMPEG_VERSION}.tar.gz (sha256 ${FFMPEG_SHA256})." \
     "Build options: see the configure line of the pitch-ffmpeg-build stage of https://github.com/fliks-app/engine/blob/main/Dockerfile." \
     "librubberband (GPL-2.0-or-later) ${RB}, Ubuntu 26.04: source with 'apt source librubberband' or https://packages.ubuntu.com/source/resolute/rubberband." \
     > /licenses/ffmpeg-pitch/SOURCE

FROM rust:1.100.0-bookworm@sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94 AS chef
RUN cargo install cargo-chef --version 0.1.78 --locked
WORKDIR /src

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
ARG CARGO_BUILD_JOBS
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json -p fliks-engine --bin fliks-engine --features karaoke
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p fliks-engine --bin fliks-engine --features karaoke

FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db

# Per-arch deb; Intel OpenCL (tonemap_opencl) is amd64-only, arm64 is CPU-only.
ARG TARGETARCH
ARG JELLYFIN_FFMPEG_VERSION=8.1.3-2
ARG JELLYFIN_FFMPEG_SHA256_AMD64=e8876066aa6579b1a00e21381e5400021e53a982723257bec6a3cef6c1ad4068
ARG JELLYFIN_FFMPEG_SHA256_ARM64=7275caec563f0a306bae222767eb56510febac4245b62fcf25ab77bf85bf0f5c
# ONNX Runtime (CPU) for the model jobs, loaded at run time by the engine. A CUDA or OpenVINO build
# of the same library can be mounted over it (`ORT_DYLIB_PATH`).
ARG ONNXRUNTIME_VERSION=1.31.1
# The NuGet package (every platform in one archive), as tools/karaoke-pack/pins.env.
ARG ONNXRUNTIME_SHA256=6871ccbc97f3d5bdb4095a1dcec33aa78d56f6ed8de5980ef5fa1d9f2e7c679a

COPY tools/ocr-pip/requirements.txt tools/ocr-pip/requirements-nodeps.txt /tmp/
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates wget libchromaprint-tools mkvtoolnix librubberband3 libvulkan1 mesa-vulkan-drivers \
    python3 python3-pip tesseract-ocr \
    tesseract-ocr-eng tesseract-ocr-fra tesseract-ocr-spa tesseract-ocr-deu tesseract-ocr-ita \
    tesseract-ocr-por tesseract-ocr-nld tesseract-ocr-swe tesseract-ocr-dan tesseract-ocr-nor \
    tesseract-ocr-fin tesseract-ocr-pol tesseract-ocr-ces tesseract-ocr-slk tesseract-ocr-hun \
    tesseract-ocr-ron tesseract-ocr-ell tesseract-ocr-rus tesseract-ocr-ukr tesseract-ocr-bul \
    tesseract-ocr-srp tesseract-ocr-hrv tesseract-ocr-tur tesseract-ocr-ara tesseract-ocr-heb \
    tesseract-ocr-fas tesseract-ocr-hin tesseract-ocr-tha tesseract-ocr-vie tesseract-ocr-ind \
    tesseract-ocr-jpn tesseract-ocr-kor tesseract-ocr-chi-sim \
  && python3 -m pip install --no-cache-dir --break-system-packages --ignore-installed --no-deps --require-hashes -r /tmp/requirements.txt -r /tmp/requirements-nodeps.txt \
  && rm /tmp/requirements*.txt \
  && if [ "$TARGETARCH" = "amd64" ]; then apt-get install -y --no-install-recommends intel-opencl-icd; fi \
  && wget -q -O /tmp/jellyfin-ffmpeg.deb "https://github.com/jellyfin/jellyfin-ffmpeg/releases/download/v${JELLYFIN_FFMPEG_VERSION}/jellyfin-ffmpeg8_${JELLYFIN_FFMPEG_VERSION}-resolute_${TARGETARCH}.deb" \
  && if [ "$TARGETARCH" = "amd64" ]; then FF_SHA256="$JELLYFIN_FFMPEG_SHA256_AMD64"; else FF_SHA256="$JELLYFIN_FFMPEG_SHA256_ARM64"; fi \
  && echo "${FF_SHA256}  /tmp/jellyfin-ffmpeg.deb" | sha256sum -c - \
  && apt-get install -y --no-install-recommends /tmp/jellyfin-ffmpeg.deb \
  && ln -sf /usr/lib/jellyfin-ffmpeg/ffmpeg /usr/local/bin/ffmpeg \
  && ln -sf /usr/lib/jellyfin-ffmpeg/ffprobe /usr/local/bin/ffprobe \
  && rm -f /tmp/jellyfin-ffmpeg.deb \
  && if [ "$TARGETARCH" = "amd64" ]; then ORT_ARCH=x64; else ORT_ARCH=arm64; fi \
  && wget -q -O /tmp/ort.nupkg "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/${ONNXRUNTIME_VERSION}/microsoft.ml.onnxruntime.${ONNXRUNTIME_VERSION}.nupkg" \
  && echo "${ONNXRUNTIME_SHA256}  /tmp/ort.nupkg" | sha256sum -c - \
  && python3 -m zipfile -e /tmp/ort.nupkg /tmp/ort \
  && cp /tmp/ort/runtimes/linux-${ORT_ARCH}/native/libonnxruntime*.so /usr/local/lib/ \
  && install -D -m 644 /tmp/ort/LICENSE /usr/share/doc/onnxruntime/LICENSE \
  && install -D -m 644 /tmp/ort/ThirdPartyNotices.txt /usr/share/doc/onnxruntime/ThirdPartyNotices.txt \
  && rm -rf /tmp/ort.nupkg /tmp/ort \
  && rm -f /usr/share/vulkan/icd.d/lvp_icd*.json \
  && apt-get purge -y wget python3-pip && apt-get autoremove -y \
  && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/fliks-engine /usr/local/bin/fliks-engine
COPY --from=vobsub-ocr-build /opt/subtile-ocr/bin/subtile-ocr /usr/local/bin/subtile-ocr
COPY --from=whisper-build /src/build/bin/whisper-cli /usr/local/bin/whisper-cli
COPY --from=whisper-build /licenses/whisper.cpp /usr/share/doc/whisper.cpp
COPY --from=pitch-ffmpeg-build /src/ffmpeg /usr/local/bin/ffmpeg-pitch
COPY --from=pitch-ffmpeg-build /licenses/ffmpeg-pitch /usr/share/doc/ffmpeg-pitch
ENV ORT_DYLIB_PATH=/usr/local/lib/libonnxruntime.so
# Without a locale mkvtoolnix reads its arguments as ASCII and cuts a path at the first non-ASCII byte.
ENV LANG=C.UTF-8

# The container toolkit mounts libnvidia-opencl.so on NVENC hosts but not its ICD entry (harmless elsewhere).
RUN mkdir -p /etc/OpenCL/vendors && echo 'libnvidia-opencl.so.1' > /etc/OpenCL/vendors/nvidia.icd

# group=root + g=u: writable by an arbitrary uid with gid 0 (`--user <uid> --group-add 0`); mount a volume to keep it.
ENV FLIKS_TRANSCODE_DIR=/transcode
# Downloaded models live in `/data/models` (`/v1/models`); a volume on `/data` keeps them across container replacements.
ENV FLIKS_DATA_DIR=/data
# A container never updates itself: the image tag is the version (docs/spec/nodes.md P18).
ENV FLIKS_IN_CONTAINER=1
RUN mkdir -p /transcode /data && chgrp 0 /transcode /data && chmod g=u /transcode /data

EXPOSE 7400 4848
ENTRYPOINT ["fliks-engine"]
CMD ["--listen", "0.0.0.0:7400"]
