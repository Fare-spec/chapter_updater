# Chapter updater

## Monitoring with Uptime Kuma

The service exposes an HTTP health response on port `8080`. It returns `200` while
the service works. A failure returns a code identifying the affected dependency:

- `500` / `state_io_failed`: the local chapter state cannot be read or written
- `502` / `upstream_fetch_failed`: the chapter site or SSH tunnel is unavailable
- `424` / `discord_notification_failed`: Discord rejected a notification
- `503` / `unavailable`: an uncategorized service failure

Create an **HTTP(s)** monitor in Uptime Kuma with these settings:

- URL: `http://chapter-updater:8080` when Kuma shares the Compose network
- Heartbeat interval: `60` seconds
- Retries: choose the number needed to tolerate brief tunnel interruptions
- Retry interval: `60` seconds
- Accepted status codes: `200-299`

The production Compose configuration sets `HEALTH_STALE_AFTER_SECS=0`, so Uptime
Kuma—not Chapter Updater—controls repeated checks, retry timing, and notifications.

The listener and non-Compose default grace period can be changed with environment
variables:

```dotenv
HEALTH_STALE_AFTER_SECS=900
HEALTH_ADDR=0.0.0.0:8080
```

The JSON response includes `failure_age_seconds`, which is useful when checking
the endpoint manually.

## Docker deployment

The Compose service uses normal bridge networking and joins the existing external
network named `monitoring`. It does not publish port `8080` on the VPS. Uptime
Kuma must also be attached to `monitoring` and can monitor either
`http://chapter-updater:8080` or `http://chapter-updater:8080/health`.

Chapter Updater sends its web requests through
`socks5h://host.docker.internal:1080`. On Linux, Compose maps that hostname to the
Docker host gateway. This mapping only supplies an address; it does **not** prove
that the SOCKS listener is reachable from a bridge container.

In particular, a SOCKS process listening only on `127.0.0.1:1080` will generally
not accept traffic addressed to the Docker host gateway. Do not expose it on
`0.0.0.0` by default. Prefer listening on a Docker-facing/private host address and
restricting port `1080` with the VPS firewall. The correct address and firewall
rules depend on the VPS and must be verified there.

After pulling this change on the VPS, ensure the external network already exists
(normally it is the network used by Uptime Kuma), then deploy:

```bash
docker network inspect monitoring
docker compose pull
docker compose up -d --force-recreate chapter-updater
docker compose logs --tail=100 chapter-updater
```

Set `KUMA_CONTAINER` to the actual Uptime Kuma container name, then verify Docker
DNS and the internal health endpoint from that container:

```bash
KUMA_CONTAINER=uptime-kuma
docker exec "$KUMA_CONTAINER" getent hosts chapter-updater
docker exec "$KUMA_CONTAINER" curl -fsS http://chapter-updater:8080
```

If the Kuma image does not contain `getent` or `curl`, run equivalent tools from a
temporary diagnostic container on the same network; do not install tools into the
running Kuma container:

```bash
docker run --rm --network monitoring busybox nslookup chapter-updater
docker run --rm --network monitoring curlimages/curl:latest -fsS http://chapter-updater:8080
```

Inspect the host-side SOCKS listener and confirm that the health port was not
published:

```bash
sudo ss -lntp | grep ':1080'
docker ps --format 'table {{.Names}}\t{{.Ports}}'
sudo ss -lntp | grep ':8080'
```

The final `grep ':8080'` should produce no output. These checks establish the
local listener and Docker configuration separately; successful chapter-updater
logs or an in-container proxy test are still required before concluding that the
SOCKS proxy is reachable from the service.
