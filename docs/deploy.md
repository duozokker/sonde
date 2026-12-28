# Hosting Sonde

Sonde is one process with one data directory. Put it behind HTTPS, set `SONDE_API_TOKEN`, and
set `SONDE_PUBLIC_URL` to the address that people and agents use.

| You need | Run it on |
|---|---|
| Search, scrape, crawl, map | Any container host, for example Railway |
| Browser sessions with saved logins | A machine of your own with Docker |

Chromium runs only inside its own sandbox, and that needs user namespaces.
[docker/docker-compose.yml](../docker/docker-compose.yml) brings the seccomp profile that
allows them, [install.md](install.md#docker) the commands. Do not host Sonde with
`SONDE_CHROMIUM_NO_SANDBOX=1`: a page that breaks into Chromium could then read your token
and every saved login.

## Railway

Measured on 28 December 2026. Railway starts a service as a small virtual machine, where
Chromium's sandbox works, only while it has neither a volume nor a static outbound address.
With either of them, use the engine without browsers:

1. Add a service from the image `ghcr.io/duozokker/sonde:engine` with a volume at `/data`.
2. Set `SONDE_API_TOKEN`, `PORT=7317` and `RAILWAY_RUN_UID=0`. Railway mounts volumes as root,
   so this start command hands the volume over and then drops root:

   ```sh
   /bin/bash -c "chown sonde:sonde /data && exec tini -- setpriv --reuid=10001 --regid=10001 --init-groups sonde serve"
   ```

3. Set the health check to `/healthz`.
4. Search works without more. For a second leg, add a service from the SearXNG image named in
   the Docker setup with [these settings](../docker/searxng/settings.yml), keep it private, and
   point `SONDE_SEARXNG_URL` at its internal address.
5. If your proxy admits known addresses only, turn on static outbound IPs. Other customers
   share those addresses, so prefer a proxy with a password.

## Larger and smaller

- **Larger:** give the machine more memory and raise `SONDE_MAX_SESSIONS`.
  [bench/README.md](../bench/README.md) shows what one with 4 cores and 16 GB carried.
- **More than one copy:** search, scrape and map keep nothing that another copy needs, so
  those can run side by side. Crawls and browser sessions belong to the copy that started them.
- **Smaller:** an idle server takes about 20 MB. Browsers start on demand.
