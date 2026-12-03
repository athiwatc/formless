FROM node:24-bookworm-slim

WORKDIR /app
COPY --chown=node:node relay/ ./relay/
RUN mkdir -p /data && chown node:node /data

ENV NODE_ENV=production
VOLUME /data
EXPOSE 8787
USER node

CMD ["node", "relay/dev.mjs", "--host", "0.0.0.0", "--port", "8787", "--database", "/data/relay.sqlite"]
