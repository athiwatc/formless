FROM node:24-bookworm-slim

WORKDIR /app
# Include only runtime files; local Wrangler state and tooling stay outside.
COPY --chown=node:node relay/package.json relay/worker.js relay/dev.mjs relay/dev-errors.mjs relay/dev-storage.mjs relay/persistent-storage.mjs ./relay/
COPY --chown=node:node relay/room-budget.mjs relay/push.mjs relay/daemon-claim.mjs ./relay/
COPY --chown=node:node relay/web/ ./relay/web/
RUN mkdir -p /data && chown node:node /data

ENV NODE_ENV=production
VOLUME /data
EXPOSE 8787
USER node

CMD ["node", "relay/dev.mjs", "--host", "0.0.0.0", "--port", "8787", "--database", "/data/relay.sqlite"]
