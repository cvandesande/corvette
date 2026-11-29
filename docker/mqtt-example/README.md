# MQTT example broker

A local mosquitto for the camera file's `[mqtt]` table. You create both credential files.

Create the broker's password file (one command, prompts twice):

    docker compose run --rm mosquitto mosquitto_passwd -c /mosquitto/passwd/passwd corvette

Create the file the NVR reads through `secret_file`, using the same password:

    mkdir -p secrets && install -m 600 /dev/null secrets/mqtt-password && read -rsp 'secret: ' s && printf '%s\n' "$s" > secrets/mqtt-password && sudo chown 65532:65532 secrets/mqtt-password

Start the broker:

    docker compose up -d mosquitto

The link is plain TCP on the compose network, as a ClusterIP is inside the cluster; no TLS is
configured and `[mqtt.tls]` stays refused at start until the TLS client lands. The image tag is
the deployed cluster broker's (`eclipse-mosquitto:2.0.20`, checked 2026-11-28). Set broker ACLs
so only named accounts write `corvette/+/enabled/set`.

## The NVR service

`compose.yaml` also carries `corvette-nvr` under the `nvr` profile: `docker compose up` starts
mosquitto alone, `docker compose --profile nvr up` adds the NVR. Put `cameras.toml` beside
`compose.yaml`; uid 65532 owns it and the secret file, each mode 0600.

Set `--socket` per site in the service `command`, and `CORVETTE_API_SOCKET` in its `environment`,
the Unix socket path the API listens on. The `tmpfs` entry gives uid 65532 a writable parent for
the ipc socket directory the service creates. `CORVETTE_API_ACTIVITY_BACKING=corvette` answers the
activity route from Corvette's own index, which is all this example deploys.

The `[mqtt]` table in `cameras.toml` that matches this broker:

```toml
[mqtt]
enabled = true
host = "mosquitto"
username = "corvette"
secret_file = "/run/secrets/mqtt-password"
commands = true
```
