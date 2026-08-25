# Chapter updater

## Monitoring with Uptime Kuma

The service exposes `GET /health` on port `8080`. This is a functional health
check. It returns `200` while the service works, including during a failure's
initial 15-minute grace period. A sustained failure returns a code identifying
the affected dependency:

- `500` / `state_io_failed`: the local chapter state cannot be read or written
- `502` / `upstream_fetch_failed`: the chapter site or SSH tunnel is unavailable
- `424` / `discord_notification_failed`: Discord rejected a notification
- `503` / `unavailable`: an uncategorized service failure

Short SSH tunnel interruptions therefore do not make the monitor go down.

Create an **HTTP(s)** monitor in Uptime Kuma with these settings:

- URL: `http://chapter-updater:8080/health` when Kuma shares the Compose network
- Heartbeat interval: `60` seconds
- Retries: `3`
- Retry interval: `60` seconds
- Accepted status codes: `200-299`

With the defaults, a notification is sent after roughly 18 minutes of continuous
fetch failure (15-minute health grace plus retries), rather than for every brief
tunnel outage.

When using `compose.ssh-tunnel.yaml`, the updater uses the host network and is no
longer on the Compose network. Point Kuma at the Docker host's LAN address instead,
for example `http://192.168.1.10:8080/health`. Do not use `localhost` unless Kuma
also uses host networking.

The grace period and listener can be changed in `.env`:

```dotenv
HEALTH_STALE_AFTER_SECS=900
HEALTH_ADDR=0.0.0.0:8080
```

The JSON response includes `failure_age_seconds`, which is useful when checking
the endpoint manually. Failure codes are only exposed after the configured grace
period; until then the response remains `200` so Kuma does not start alert retries.
