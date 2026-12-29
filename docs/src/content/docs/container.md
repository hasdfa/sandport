---
title: Docker image
description: Run the Sandport server from GitHub Container Registry on a dedicated Linux host.
---

The [public GHCR image](https://github.com/hasdfa/sandport/pkgs/container/sandport) includes the release binary, Docker CLI and Buildx for Linux AMD64 and ARM64. Pin `1.5.1` or `v1.5.1` for this release. The `latest` tag follows the newest stable release.

This setup runs the Sandport server in a container. In the [quick start](/sandport/quick-start/) the server runs directly on Linux. Both use the host’s Docker Engine to create a separate container for each sandbox. That’s why the commands below pull two images. The server runs `ghcr.io/hasdfa/sandport` and the default sandbox runs `alpine:3.22`.

## Check the image

```bash
docker run --rm ghcr.io/hasdfa/sandport:1.5.1 --version
```

## Start the service

:::caution[Use a dedicated Linux host]
Access to the Docker socket grants the equivalent of root privileges on the host. Sandport uses the socket to create sibling containers and host networking to reach private preview ports. The API listens on loopback.
:::

Use a Linux 5.6 or later host with a local Docker Engine and make sure port 8787 is free. The seccomp profile of the server's container must allow `openat2`. Start in a private directory on a filesystem that allows execution. Choose a path without spaces or commas. Run these commands once and save the generated key privately for upgrades.

```bash
image=ghcr.io/hasdfa/sandport:1.5.1
root="$(pwd -P)/sandport-runtime"
export SANDPORT_KEY="$(openssl rand -hex 32)"
export SANDPORT_URL=http://127.0.0.1:8787
docker pull "$image" &&
docker pull alpine:3.22 &&
mkdir -m 700 "$root" &&
docker run -d --name sandport --network host --stop-timeout 60 \
  --user "$(id -u):$(id -g)" --group-add "$(stat -c %g /var/run/docker.sock)" \
  --cap-drop ALL --security-opt no-new-privileges \
  --mount type=bind,src=/var/run/docker.sock,dst=/var/run/docker.sock \
  --mount "type=bind,src=$root,dst=$root" --workdir "$root" \
  -e SANDPORT_KEY "$image" &&
curl -fs --retry 5 --retry-connrefused -o /dev/null "$SANDPORT_URL/healthz" &&
docker exec sandport sandport doctor
```

Try the [curl examples](/sandport/examples/) in the same shell.

Keep the bind mount and working directory at the same absolute path inside and outside the container. The Docker daemon resolves paths on the host. If the server can see `$root/.sandport-helper` only inside its own container, Docker cannot mount that helper into a guest. Sandport also keeps its database and named volumes under `$root/sandport-data` in this setup.

## Sandbox container privileges

This policy applies to sandboxes created by v1.2.0 and later. The flags in the controller's `docker run` command govern the controller. Sandport sets the guest profile when it creates each sandbox.

New sandboxes use no-new-privileges and drop all default capabilities. The built-in `default` template keeps zero. Preloaded non-default, built and patched templates receive [eight capabilities for ordinary root operations](/sandport/operations/#sandbox-container-privileges). Docker uses its default seccomp and AppArmor profiles where supported.

This policy reduces attack surface. Docker still shares the host kernel and provides no boundary for hostile tenants. Check [image compatibility](/sandport/operations/#image-compatibility) if an image relies on `sudo`, raw-socket `ping` or `chroot`.

## Stop, restart or upgrade

Stop the guests through the API before running `docker stop sandport`. Restart the service with `docker start sandport`.

To upgrade, take a verified [offline backup](/sandport/storage/#verify-a-backup-before-restore) and recreate the service with the same directory and key.

Existing sandbox containers keep their original profile. To apply the new one, [replace the sandboxes and reattach their named volumes](/sandport/lifecycle/#replace-a-sandbox-to-apply-a-new-profile).

Use the [standalone binary](/sandport/quick-start/) for local namespaces or live mounts.
