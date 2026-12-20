FROM oven/bun AS base
WORKDIR /app

FROM base AS builder

COPY package.json bun.lockb /app
RUN bun install --frozen-lockfile

COPY cookieprovider.ts .
ENV NODE_ENV=production
RUN bun build --target bun --outdir out cookieprovider.ts

FROM base AS release
# Installs Chromium (100) package.
# RUN apk add --no-cache \
#       chromium \
#       nss \
#       freetype \
#       harfbuzz \
#       ca-certificates \
#       ttf-freefont \
# bind-tools
RUN apt-get update && apt-get install -y chromium

# Tell Puppeteer to skip installing Chrome. We'll be using the installed package.
ENV PUPPETEER_EXECUTABLE_PATH=/usr/bin/chromium-browser
COPY --from=builder /app/out/cookieprovider.js /app
COPY .env .

EXPOSE 3000/tcp
ENTRYPOINT ["bun", "/app/cookieprovider.js"]

