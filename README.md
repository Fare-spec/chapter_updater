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

## Optional FlareSolverr fetching

Set `FLARESOLVERR_URL` to use FlareSolverr instead of Reqwest for the chapter page.
The app sends a `request.get` command to FlareSolverr's `/v1` API and parses the
rendered HTML returned in `solution.response`. If the variable is absent, the
existing direct/SOCKS fetch path is unchanged.

Available variables:

```dotenv
FLARESOLVERR_URL=http://flaresolverr:8191/v1
FLARESOLVERR_TIMEOUT_SECS=60
FLARESOLVERR_PROXY_URL=socks5://host.docker.internal:1080
```

`FLARESOLVERR_PROXY_URL` is optional and is passed to the browser launched by
FlareSolverr. It is intentionally separate from `PROXY_URL`: the Chapter Updater
container uses `PROXY_URL`, while the FlareSolverr container must be able to reach
its own proxy URL. FlareSolverr documents `socks5://` for this API field rather
than `socks5h://`.

An optional Compose override runs FlareSolverr internally on the existing
`monitoring` network without publishing port `8191`:

```bash
docker compose -f compose.yaml -f compose.flaresolverr.yaml config
docker compose -f compose.yaml -f compose.flaresolverr.yaml pull
docker compose -f compose.yaml -f compose.flaresolverr.yaml up -d --force-recreate
docker compose -f compose.yaml -f compose.flaresolverr.yaml logs --tail=100 chapter-updater flaresolverr
```

The override gives the FlareSolverr container the Linux host-gateway mapping
because that container—not Chapter Updater—opens the SOCKS connection. The same
listener caveat applies: a proxy bound only to `127.0.0.1:1080` will generally not
be reachable through the Docker host gateway. Verify this on the VPS; the local
configuration cannot prove proxy reachability.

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
