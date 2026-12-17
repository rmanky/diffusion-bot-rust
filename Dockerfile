FROM rust:bookworm as builder

WORKDIR /prod
COPY Cargo.lock .
COPY Cargo.toml .
RUN mkdir .cargo
# This is the trick to speed up the building process.
RUN cargo vendor > .cargo/config

COPY . .
RUN cargo build --release

# Use any runner as you want
# But beware that some images have old glibc which makes rust unhappy
FROM debian:bookworm-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    openssl ca-certificates tzdata bubblewrap bash python3 curl git jq \
    && curl -fsSL --retry 3 https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp \
    && chmod 0755 /usr/local/bin/yt-dlp \
    && case "$(dpkg --print-architecture)" in \
         amd64) deno_arch="x86_64" ;; \
         arm64) deno_arch="aarch64" ;; \
         *) echo "Unsupported architecture for Deno" >&2; exit 1 ;; \
       esac \
    && curl -fsSL --retry 3 "https://github.com/denoland/deno/releases/latest/download/deno-${deno_arch}-unknown-linux-gnu.zip" -o /tmp/deno.zip \
    && python3 -m zipfile -e /tmp/deno.zip /usr/local/bin \
    && chmod 0755 /usr/local/bin/deno \
    && rm /tmp/deno.zip \
    && deno --version \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /prod/data/wordle_history.json /app/data/wordle_history.json
COPY --from=builder /prod/target/release/diffusion-bot-rust /bin
