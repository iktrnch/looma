# Publish the webhook listener

Use a public HTTPS hostname such as `hooks.example.com`. Enter the origin alone in Looma. The wizard checks its format and DNS answers. It does not send a test delivery.

Forward only `/webhooks/linear` and `/webhooks/github` to port **5661**. Keep the original body and signature headers. Keep port **5662** on loopback. From another machine, run `ssh -L 5662:127.0.0.1:5662 USER@HOST` and open <http://127.0.0.1:5662> there.

## Cloudflare Tunnel

Follow the [Cloudflare Tunnel setup guide](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/) to create a tunnel, run its connector on the Looma host and route your DNS name to it. For a locally managed tunnel, add these [ingress rules](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/local-management/configuration-file/) to the tunnel configuration. Replace the example hostname.

```yaml
ingress:
  - hostname: hooks.example.com
    path: ^/webhooks/(linear|github)$
    service: http://127.0.0.1:5661
  - service: http_status:404
```

Run `cloudflared tunnel ingress validate` and restart the connector. If using an existing tunnel, place the two-path rule before any broader rule and keep a single final catch-all.

## Caddy or another HTTPS proxy

Point your hostname at the proxy. For [Caddy](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy) on the host, use this site block.

```caddyfile
hooks.example.com {
    @hooks path /webhooks/linear /webhooks/github
    handle @hooks {
        reverse_proxy 127.0.0.1:5661
    }
    handle {
        respond 404
    }
}
```

For a proxy on the Compose network use `looma:5661` as the upstream. Configure other proxies with the same exact path allowlist. Do not forward the entire hostname to setup.

## After startup

The webhook listener stays offline during setup. After switching to operations mode, check that the public root and `/api/setup` return 404 and never show the wizard. Trigger an actual subscribed event in each app and inspect its delivery history for a successful signed request. If a proxy returns 502, check that operations mode started and that the connector can reach port 5661.
