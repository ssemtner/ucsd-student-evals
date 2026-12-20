# cookieprovider

Logs into the UCSD SET site (SSO + Duo passcode from `duo-client`) with headless
Chromium and hands out session cookies to the scraper.

The SET site serializes requests per `ASP.NET_SessionId`, so `POST /cookies?n=N`
returns N independent sessions: one Duo login, then N-1 extra sessions minted by
dropping the site's cookies and re-running SSO (about 1-2s each, no Duo prompt).
`POST /cookies` without `n` returns a single session in the original flat format.

## Deploy (on the VPS)

The image is built locally on the VPS and run by the `ucsd-student-evals` swarm
stack. `.env` (see `.env.example`) is copied into the image.

```sh
docker build -t cookieprovider:latest .
docker service update --force --image cookieprovider:latest ucsd-student-evals_cookieprovider
```
