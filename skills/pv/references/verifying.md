# Verifying a change over HTTPS

PV serves linked Projects with serving enabled at `https://<hostname>` using a certificate from its local certificate authority (CA). Setup installs trust for that CA. PHP routes also cover one-label subdomains such as `https://tenant.acme.test`. A `proxy:` route uses the primary hostname.

Never turn off certificate verification (`curl -k`, `verify: false`, `NODE_TLS_REJECT_UNAUTHORIZED=0`) to make a check pass. Point the client at PV's CA instead:

```
~/.pv/certificates/ca.pem
```

## By client

| Client | What to do |
| --- | --- |
| `curl` | Use the system trust store if the binary supports it. Use `--cacert "$HOME/.pv/certificates/ca.pem"` to specify PV's CA explicitly. |
| PHP run by PV | Pass the CA: `CURLOPT_CAINFO`, the stream context's `ssl.cafile`, or in Laravel `Http::withOptions(['verify' => getenv('HOME').'/.pv/certificates/ca.pem'])`. This replaces PHP's default roots, so use it only for `.test` requests. |
| Node | `NODE_EXTRA_CA_CERTS=~/.pv/certificates/ca.pem node …` adds the CA to Node's roots. |
| Chrome and Chromium-based browsers, including Playwright's Chromium and Chrome DevTools | Trust the CA through the system store on macOS and the NSS database on Linux. |

For other tools, look for a CA bundle setting such as `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE` or `--cacert`.

## Inside an agent sandbox

An agent sandbox can block requests to `.test` hostnames because they resolve to loopback. For example, a sandbox proxy may return `403` with `resolved to a loopback address` before a request reaches PV.

Report the sandbox refusal and ask the developer to verify from a session that can reach the site. For that specific error in Claude Code, its sandbox documentation explains how the developer can allow the hostname and its loopback address with port `443`. [Claude Code sandbox documentation](https://code.claude.com/docs/en/sandboxing#an-allowed-hostname-is-refused-with-resolved-to-a-loopback-address)

## Reading the response

- A failed TLS handshake, such as curl's `tlsv1 alert internal error`, can mean PV has no certificate for that route yet. Check the hostname with `pv list --json` and the Gateway with `pv status --json` and `pv logs --gateway`.
- An untrusted-certificate error can mean the client reached the wrong endpoint. Check the hostname and certificate issuer first. Follow a trust repair hint only if `pv doctor` identifies a trust problem.
- A `502` or `504` can come from the Gateway when the upstream PHP worker or app server is unreachable or slow. Check `pv status --json` and `pv logs --gateway`. For a PHP worker, pass its track or its extension-specific runtime key to `pv logs --worker`.
- If the application returned the error, check its logs, such as `storage/logs/laravel.log`.
