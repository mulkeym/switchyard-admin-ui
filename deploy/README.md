# Deploy switchyard-server

Container image for the native server plus the `/admin` UI.

## First run (this machine)

```bash
cp deploy/config/routes.example.toml deploy/config/routes.toml
# edit base_url and model ids
docker compose up --build -d
```

Admin UI: `http://127.0.0.1:4000/admin`  
Bootstrap login: `admin` / `password123` (must change on first sign-in).

`deploy/config/` is mounted at `/config`. `admin-users.json` is created there on first boot. The directory must be writable by uid 1000.

To publish on another host port:

```bash
SWITCHYARD_PORT=4001 docker compose up --build -d
```

Models on the same host use `http://host.docker.internal:<port>/v1` in `routes.toml`.

## Fork CI image

Push this branch to your GitHub fork. `.github/workflows/docker.yml` builds the image on every matching push and publishes it to:

`ghcr.io/<you>/<repo>/switchyard-server:<branch>`

On the other server:

```bash
export SWITCHYARD_IMAGE=ghcr.io/<you>/<repo>/switchyard-server:<branch>
docker compose pull
docker compose up -d
```

GitHub may keep the package private until you set it public, or `docker login ghcr.io` with a PAT that has `read:packages`.

## Updates

```bash
git fetch upstream
git rebase upstream/main
git push --force-with-lease
# wait for the image workflow, then on the server:
docker compose pull && docker compose up -d
```
