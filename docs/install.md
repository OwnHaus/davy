# Install Davy

These steps install Davy on a Linux server with systemd, or on a Mac for one person. A coding agent can follow them from top to bottom. Each step has the command, what it prints when it works, and what to do when it does not.

Run every command as a user who may use `sudo`. Davy itself runs as its own user and never as root.

## Before you start

Ask the person two things and nothing else:

1. **The public URL**, the address apps and agents will reach Davy at, such as `https://davy.example.com`. Ask whether a TLS proxy (Caddy, nginx, a load balancer) already serves that name. On a laptop for one person, use `http://127.0.0.1:8000`.
2. **Optional: an SMTP server** for alert e-mail, its host and port, and the sender address. Do not ask for the SMTP password. The person types it in step 5, so it never passes through you. Without SMTP, alerts go to webhooks and Slack.

In the commands below, replace `https://davy.example.com` with the public URL. Keep `/var/lib/davy` as the data directory unless the person names another one. On a Mac for one person, leave out `sudo runuser -u davy --` and use the data directory from step 4.

## 1. Get the binary

Pick the file for the machine: `davy-x86_64-unknown-linux-musl`, `davy-aarch64-unknown-linux-musl`, `davy-aarch64-apple-darwin` or `davy-x86_64-apple-darwin`. Download it with the checksums and check it before you run it:

<!-- e2e: skip, the test container already has the binary -->
```sh
FILE=davy-x86_64-unknown-linux-musl
curl -fsSLO "https://github.com/OwnHaus/davy/releases/latest/download/$FILE"
curl -fsSLO "https://github.com/OwnHaus/davy/releases/latest/download/SHA256SUMS"
grep " $FILE\$" SHA256SUMS | sha256sum -c -
```

It prints `davy-x86_64-unknown-linux-musl: OK`. On a Mac, use `shasum -a 256 -c -` in place of `sha256sum -c -`.

When `gh` is installed, also check that GitHub built the file from the Davy repository:

<!-- e2e: skip, the test container already has the binary -->
```sh
gh attestation verify "$FILE" --repo OwnHaus/davy --format json | grep -c '"verificationResult"'
```

It prints `1` or more, one per attestation that passed. Without `--format json`, `gh` prints the result only in an interactive terminal. Run by an agent, it prints nothing and exits 0 when the check passed.

Davy 0.1.0 was built before the repository moved to `OwnHaus/davy`, and GitHub keeps its attestations under the old owner. For 0.1.0, `gh` answers `HTTP 404`: run the same command with `--owner dominikzabcik` in place of `--repo OwnHaus/davy`.

If either check fails, stop and tell the person. Do not run the file.

For a machine without a release build, build from source instead (needs Rust, Node and pnpm): `git clone https://github.com/OwnHaus/davy && cd davy && scripts/ui && cargo build --release`, then use `target/release/davy` as the file.

A machine with 2 GB of RAM is enough. Idle, the server holds about 25 MB, and at the most logs it takes in on 2 CPUs about 200 MB of heap, with up to 550 MB counting the index files it maps, which the kernel drops when it needs the room. A flood of spans and logs at once peaked at 425 MiB of heap for both writers, about 750 MiB with the request bodies they hold, before SQLite, which 2 GB still holds. A build from source on Linux uses glibc's allocator, which ingests over twice as fast but keeps about 250 MB after a burst and peaks near 1 GB. On a 2 GB machine, run `sudo systemctl edit davy` after step 6 and add `Environment=MALLOC_ARENA_MAX=2` under `[Service]` for such a build: about a quarter lower peak for about a quarter slower ingest. The release files and the Docker image use musl's allocator, where the variable does nothing. The measurements are in `docs/design.md`, "Memory on a small machine".

Spans need free disk on the data directory's volume. While it has less free space than 5% of its size, at least 1 GiB and at most 10 GiB, the server refuses new spans with `429` until the floor plus 1% of the volume, at most 2 GiB, is free again: a 20 GB disk stops taking spans at 1.1 GB free, a 100 GB one at 5 GB and a 1 TB one at 10.7 GB. Errors and logs go on, and `davy doctor` warns on its `disk` line with the floor of the volume.

## 2. Put it on the path

<!-- e2e: skip, the test container already has the binary -->
```sh
sudo install -m 755 "$FILE" /usr/local/bin/davy
davy --version
```

It prints `davy` and the version.

On a Mac for one person, install it into their home directory instead, without `sudo`:

<!-- e2e: skip, the test runs Linux -->
```sh
mkdir -p "$HOME/.local/bin"
install -m 755 "$FILE" "$HOME/.local/bin/davy"
"$HOME/.local/bin/davy" --version
```

If `davy --version` then says `command not found`, `~/.local/bin` is not on the path. Add `export PATH="$HOME/.local/bin:$PATH"` to `~/.zprofile` and open a new terminal, or call Davy by its full path.

## 3. Create the davy user and the data directory

On a Mac for one person, skip this step. Davy runs as that person and keeps its data in their home directory (step 4).

```sh
sudo useradd --system --home-dir /var/lib/davy --shell /usr/sbin/nologin davy
sudo install -d -o davy -g davy -m 700 /var/lib/davy
```

Both print nothing. If `useradd` says the user already exists, go on.

## 4. Run setup

```sh
sudo runuser -u davy -- davy setup --data /var/lib/davy --public-url https://davy.example.com --service systemd --trusted-proxy 127.0.0.1
```

It prints JSON with the files it wrote and the commands to run next. It writes a random admin token to `/var/lib/davy/token` and the settings to `/var/lib/davy/setup.json`, which the server reads at start. Running it again keeps the token and replaces the settings, so give every flag again.

`--trusted-proxy 127.0.0.1` says that the TLS proxy runs on this machine, so Davy believes the visitor's address the proxy writes in `X-Forwarded-For` and puts it in sign-in log lines instead of `127.0.0.1`. When the proxy runs on another machine, give its address or network instead, such as `--trusted-proxy 10.0.0.0/24`, and repeat the flag for each. Davy reads the header only from these addresses, so leave out a network that machines you do not control share. The proxy must append the address it saw to the header, as Caddy does on its own; nginx needs `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`, or it passes on what the visitor wrote and the visitor names the address Davy logs. Without the flag, every client is the address its connection came from, and when a proxy on this machine or a private network sends the header anyway, `sudo journalctl -u davy` names the flag to add once per start.

On a Mac for one person, run it as that person:

<!-- e2e: skip, the test runs Linux -->
```sh
davy setup --data "$HOME/.local/share/davy" --public-url http://127.0.0.1:8000 --service launchd
```

When it fails, the error says what to change. Run setup again after the change.

## 5. Optional: e-mail alerts

Skip this step when the person gave no SMTP server. The SMTP URL holds a password, so it goes into a file only the davy user can read, never on a command line, and the person writes it themselves. Ask the person to run this in their own terminal on the server, paste the URL, press Enter and then Ctrl-D:

<!-- e2e: skip, the test has no SMTP server -->
```sh
sudo runuser -u davy -- sh -c 'umask 077 && cat > /var/lib/davy/smtp-url'
```

The URL is `smtps://user:password@smtp.example.com:465` for port 465, or `smtp://user:password@smtp.example.com:587?tls=required` for STARTTLS on port 587. Davy refuses a password without TLS. Characters such as `@`, `:` or `/` in the user or password must be percent-encoded, `@` as `%40`.

When the person says it is done, run setup again with the sender:

<!-- e2e: skip, the test has no SMTP server -->
```sh
sudo runuser -u davy -- davy setup --data /var/lib/davy --public-url https://davy.example.com --service systemd --trusted-proxy 127.0.0.1 --mail-from 'Davy <alerts@example.com>'
```

Setup prints the same JSON as before. Step 8 checks that the SMTP server accepts the login.

## 6. Start the service

On Linux, run these commands. They match `next` in the JSON of step 4. The first one generates the systemd unit and writes it to `/etc/systemd/system` only when that worked, so a failed run leaves an installed unit as it was. The unit holds only the binary, the data directory and the user, never anything from the data directory, so the davy user cannot change what root installs.

```sh
unit="$(davy systemd-unit --data /var/lib/davy --user davy)" && printf '%s\n' "$unit" | sudo tee /etc/systemd/system/davy.service > /dev/null
sudo systemctl daemon-reload
sudo systemctl enable davy
sudo systemctl restart davy
```

`systemctl enable` prints that it created a symlink. The others print nothing. On a stop the server first writes the spans and logs it holds, which took up to 25 s on a fast laptop and takes longer on a small server; systemd waits 90 s before it kills it, so leave `TimeoutStopSec` at that default or at 60 s or more. On a Mac, run the commands in `next` instead. They wait for an old job to exit before they load the new one, up to 70 s, and the job they load has 60 s to stop. If the service does not start, `sudo journalctl -u davy -n 50` shows why.

## 7. TLS

Skip this step when the public URL starts with `http://127.0.0.1`, or when a TLS proxy already serves the name and forwards to `127.0.0.1:8000`.

Otherwise install Caddy, which gets a certificate on its own. The name must already point at this server in DNS, and ports 80 and 443 must be open. Install it, keep a copy of its config and compare the config with the one the package installed:

<!-- e2e: skip, the test has no public name -->
```sh
sudo apt-get install -y caddy
sudo cp -np /etc/caddy/Caddyfile /etc/caddy/Caddyfile.before-davy
sudo md5sum /etc/caddy/Caddyfile
dpkg-query -W -f='${Conffiles}\n' caddy
```

Do not print the Caddyfile itself. It can hold passwords of the other sites it serves. When the checksum from `md5sum` is the one `dpkg-query` lists for `/etc/caddy/Caddyfile`, the file is still the package's sample, so start Davy's config from an empty file:

<!-- e2e: skip, the test has no public name -->
```sh
sudo install -m 644 /dev/null /etc/caddy/Caddyfile.davy
```

When the checksums differ, the file serves other sites, so start from a copy of it and Davy goes after them:

<!-- e2e: skip, the test has no public name -->
```sh
sudo cp -p /etc/caddy/Caddyfile /etc/caddy/Caddyfile.davy
```

Then add Davy, check the new file and only then put it in place and reload:

<!-- e2e: skip, the test has no public name -->
```sh
sudo tee -a /etc/caddy/Caddyfile.davy > /dev/null <<'EOF'
davy.example.com {
	reverse_proxy 127.0.0.1:8000
}
EOF
sudo caddy validate --config /etc/caddy/Caddyfile.davy --adapter caddyfile && sudo mv /etc/caddy/Caddyfile.davy /etc/caddy/Caddyfile && sudo systemctl reload caddy
```

Replace `davy.example.com` with the name from the public URL, without `https://`. `caddy validate` prints `Valid configuration` at the end. When it prints an error instead, the running config is untouched. Tell the person and show them the error.

## 8. Check the install

```sh
sudo runuser -u davy -- davy doctor --data /var/lib/davy
```

Every line starts with `ok`. A line that starts with `fail` or `warn` has a `fix:` line under it. Run the fix, then run doctor again until no line fails. `--json` prints the same checks as JSON.

Davy records its own warnings, errors and crashes in a project of its own, `davy`, or `davy-self` when a project of yours already has the slug `davy`. The `davy` line of doctor names the slug, warns when Davy crashed in the last 24 hours and names the command that shows the crash. `davy logs --data /var/lib/davy --project davy --level warn` lists Davy's own warnings of the last day. `davy serve --no-self-report` turns this off.

Then give the person the web UI, before the steps below, so they can watch them happen. Ask for their e-mail and create their user:

```sh
sudo runuser -u davy -- davy user add person@example.com --data /var/lib/davy
```

It prints a link such as `https://davy.example.com/ui/welcome#...`. The link works once and for 24 hours. Give it to the person. They set a password there and land on the setup page, which shows each of the next steps as done when Davy sees it happen. The command refuses a plain `http` public URL to another machine, because the browser would not keep the login. Run step 7 first in that case.

## 9. Connect the app

Create a project for the app. It prints the DSN, the address the app's Sentry SDK sends errors to:

```sh
sudo runuser -u davy -- davy project create my-app --data /var/lib/davy
```

It prints a URL such as `https://3f9c...@davy.example.com/1`. Running it again for the same name prints the same DSN.

Then follow the page for the app's language. Each uses the official SDK and changes only the DSN or token:

- [Node](connect/node.md)
- [Browser JavaScript with source maps](connect/browser.md)
- [Python](connect/python.md)
- [Go](connect/go.md)
- [Logs from pino and other Logtail shippers](connect/logtail.md)
- [OpenTelemetry](connect/opentelemetry.md)

## 10. Connect the coding agent

Follow [connect/agents.md](connect/agents.md). The agent then reads errors and logs over MCP and marks issues fixed.

## Sign in with your identity provider

Skip this unless the team wants to sign in to the web UI through its own identity provider instead of, or beside, passwords. Davy works with any OpenID Connect provider; the steps for Google Workspace, Entra ID, Keycloak and Authentik are below.

Register Davy at the provider as a web application with this redirect URI, the public URL of step 4 followed by `/ui/api/oidc/callback`:

```text
https://davy.example.com/ui/api/oidc/callback
```

If the provider supports back-channel logout, also register this back-channel logout URI, the public URL followed by `/ui/api/oidc/backchannel-logout`:

```text
https://davy.example.com/ui/api/oidc/backchannel-logout
```

The provider gives a client id and a client secret, and names its issuer. The secret goes into a file only the davy user can read, never on a command line, and the person writes it themselves. Ask them to run this on the server, paste the secret, press Enter and then Ctrl-D:

<!-- e2e: skip, the test has no identity provider -->
```sh
sudo runuser -u davy -- sh -c 'umask 077 && cat > /var/lib/davy/oidc-client-secret'
```

Then set the provider and restart:

<!-- e2e: skip, the test has no identity provider -->
```sh
sudo runuser -u davy -- davy oidc set --data /var/lib/davy --issuer ISSUER --client-id CLIENT_ID --label Google --domain example.com --new-people
sudo systemctl restart davy
sudo runuser -u davy -- davy doctor --data /var/lib/davy
```

The login page now shows "Sign in with Google". `--domain` lets in only e-mails of that domain; repeat it for more. `--new-people` gives a person of an allowed domain a user at their first sign-in; without it, only people added with `davy user add` get in. `--passwords off` makes the provider the only way in and ends every password session. `davy oidc show --data /var/lib/davy` prints the setting with the redirect URI and the back-channel logout URI, and `davy oidc off --data /var/lib/davy` with a restart goes back to passwords and ends every session the provider opened. The doctor line `oidc` says whether the provider answers; a line that fails names the fix.

Only an e-mail the provider marks as verified gets in. So the provider must be the company's own, one where nobody outside it can hold an address of the company's domain. The first sign-in links the provider's account to the Davy user who already has that e-mail, password users included, and signs in as them from then on. So the provider must also control who holds each address: a person who can set their own e-mail there, or get one that belonged to someone else, becomes that Davy user.

To keep someone out, remove them at the provider. With the back-channel logout URI registered, the provider tells Davy, and their sessions end at once; so do they when the person signs out at the provider. A provider without back-channel logout tells Davy nothing, and their session ends within 12 hours. `davy user remove` ends it at once, but with `--new-people` their next sign-in makes them a new user, so remove them at the provider as well.

### Google Workspace

1. In the Google Cloud console of the Workspace's organization, open Google Auth Platform. Under Audience, choose Internal, so only accounts of the Workspace can sign in.
2. Under Clients, create a client of type Web application and add the redirect URI above under Authorized redirect URIs.
3. The issuer is `https://accounts.google.com`. Add `--require-claim hd=example.com`, with the Workspace's primary domain, so a Google account outside the Workspace is refused even when its address is at your domain. `davy oidc set` refuses Google's issuer without it, unless every `--domain` is `gmail.com` or `googlemail.com`.

### Entra ID

1. In App registrations, create a registration for accounts in this organizational directory only, with a Web redirect URI, the one above.
2. Under Certificates & secrets, create a client secret and copy its value. It expires; put a new one in the file before then and restart.
3. Under Token configuration, add the optional claims `email` and `xms_edov` to the ID token. Entra sends no `email_verified`, and Davy takes `xms_edov` in its place; without it every sign-in is refused as unverified.
4. The issuer is `https://login.microsoftonline.com/TENANT_ID/v2.0`, with the directory (tenant) id of the Overview page. `common` and `organizations` do not work, as they would let in other tenants. Davy takes `xms_edov` only from `login.microsoftonline.com`, so on a sovereign cloud, `login.microsoftonline.us` or `login.partner.microsoftonline.cn`, every sign-in is refused as unverified unless the ID token carries `email_verified`.

### Keycloak

1. In the realm, create a client of type OpenID Connect with Client authentication on and only the Standard flow, and put the redirect URI above under Valid redirect URIs.
2. The secret is on the client's Credentials tab.
3. Under Logout settings, put the back-channel logout URI above under Backchannel logout URL.
4. The issuer is `https://keycloak.example.com/realms/REALM`. A user signs in only once their e-mail is marked verified in Keycloak.

### Authentik

1. Create an OAuth2/OpenID provider of client type Confidential, with the redirect URI above as a strict match, and choose a signing key. Without one Authentik signs with the client secret (`HS256`), which Davy refuses. Create an application that uses it.
2. The provider's page shows the client id, the secret and the issuer, `https://authentik.example.com/application/o/SLUG/`. Give the issuer exactly as shown, trailing `/` included.
3. A sign-in needs `email_verified` true in the ID token, and Authentik's built-in email scope mapping sends a fixed value, not a check of the address: false since 2025.10, so every sign-in is refused as unverified, and true before, for every user. Davy then trusts whatever e-mail a user holds in Authentik. So either keep "Allow users to change email" off under System, Settings, and let no enrollment or self-service flow set an address a person chooses, or give the provider a scope mapping of your own, for the `email` scope, that returns `email_verified` from an attribute your flows set only after the address is checked. With 2025.10 or later, a mapping of your own is needed in any case.

### Roles

Without roles every person who signs in is `full`: they change everything the web UI changes. To give people less, map the roles the provider puts in the ID token's top-level `roles` claim to Davy's levels, `read`, `triage` and `full`:

<!-- e2e: skip, the test has no identity provider -->
```sh
sudo runuser -u davy -- davy oidc set --data /var/lib/davy --issuer ISSUER --client-id CLIENT_ID --label SSO --passwords off --role davy-viewer=read --role davy-oncall=triage --role davy-admin=full
sudo systemctl restart davy
```

Every person still reads everything. `read` changes only the person's own account, `triage` also changes the status of issues, discards status page drafts and locks agent tokens, and `full` changes the rest. A person with several roles gets the highest level, and a person with none of the mapped roles is refused at sign-in. Names match exactly, case included. Roles need `--passwords off`, as a password sign-in would bypass them. After a restart every session is checked against the new mapping: a narrower one lowers a level at once, and a session whose roles it no longer names ends. `davy oidc set` states the whole setting, so run it with every `--role` each time; without any it warns that everyone will be full.

A role removed from a person at the provider keeps their level until their session ends, at most 12 hours, or until they sign in again. Register the back-channel logout URI above, and remove the person at the provider or sign them out there, to end their session at once.

Davy asks for the scope `openid email`, with or without a mapping. Keycloak and Entra ID, set up as below, send `roles` with it. A provider that sends `roles` only for a scope of its own needs `--scope roles`, or the scope it names, added to `davy oidc set`. Do not add a scope the provider does not know: Entra ID, Google and Okta then fail every sign-in.

- Keycloak: on the client's Client scopes tab, open its dedicated scope and add a mapper By configuration, User Client Role, with the client as Client ID, Token Claim Name `roles`, Multivalued on and Add to ID token on. Create the client roles on the client's Roles tab and assign them to users or groups.
- Entra ID: create the roles under App roles of the registration, with Allowed member types Users/Groups, and assign them to users or groups under Enterprise applications, Users and groups. Entra puts the Value of each assigned role in the ID token's `roles`.

## Backups

`davy backup` writes the whole data directory to one file: the database, the logs, the source maps, the settings and the admin token. The server keeps running and taking requests; it stops writing logs for under a second on a fast disk, a few seconds on a slow or busy one, while the backup takes its snapshot. With no server running it works the same.

A backup holds the server's secrets: the admin token, the SMTP URL, alert channel URLs, password hashes and sign-in sessions. Anyone who reads the file can act as the server's admin, so keep it where only you can read it. Davy writes it for its owner only.

```sh
sudo install -d -o davy -g davy -m 700 /var/backups/davy
sudo runuser -u davy -- davy backup --data /var/lib/davy "/var/backups/davy/davy-$(date +%F).tar.zst"
```

It prints how many files and bytes it backed up, how long the log writer paused, and that the file holds secrets. Run it as the user that owns the data directory, or it says which user to run it as, and write the file outside the data directory. `davy backup --data /var/lib/davy -` writes to stdout instead, to pipe it somewhere. With `--json` the summary is one JSON object, for a script: the file, its size as `written`, the `files` and `bytes` backed up, the `schema` and `davy_version`, the `seconds` it took, the `pause_ms` of the log writer and the names it left out; with `-` it goes to stderr. Davy 0.2.0 and older cannot pause for a backup: while one of those runs, `davy backup` refuses and says to stop it first.

### Every day

A systemd timer takes a backup every night and keeps two weeks of them:

```sh
sudo tee /etc/systemd/system/davy-backup.service > /dev/null <<'EOF'
[Unit]
Description=Back up Davy

[Service]
Type=oneshot
User=davy
UMask=0077
ExecStart=/bin/sh -c 'davy backup --data /var/lib/davy /var/backups/davy/davy-$$(date +%%F).tar.zst && find /var/backups/davy -name "davy-*.tar.zst" -mtime +14 -delete'
EOF
sudo tee /etc/systemd/system/davy-backup.timer > /dev/null <<'EOF'
[Unit]
Description=Back up Davy every night

[Timer]
OnCalendar=*-*-* 03:00
RandomizedDelaySec=1h
Persistent=true

[Install]
WantedBy=timers.target
EOF
sudo systemctl daemon-reload
sudo systemctl enable --now davy-backup.timer
sudo systemctl start davy-backup.service
```

The last command takes a backup now and returns when it is done; `sudo journalctl -u davy-backup -n 20` shows what it printed. `davy doctor` warns when the last backup is 7 days old or more, so a timer that stopped working shows there.

Without systemd, a line in `/etc/cron.d/davy-backup` does the same:

<!-- e2e: skip, the test uses the systemd timer -->
```sh
echo '0 3 * * * davy davy backup --data /var/lib/davy /var/backups/davy/davy-$(date +\%F).tar.zst > /dev/null && find /var/backups/davy -name "davy-*.tar.zst" -mtime +14 -delete' | sudo tee /etc/cron.d/davy-backup > /dev/null
```

On a Mac for one person, run `crontab -e` and add a line such as `0 3 * * * $HOME/.local/bin/davy backup --data $HOME/.local/share/davy $HOME/Backups/davy-$(date +\%F).tar.zst > /dev/null`.

### Off the host

A backup on the server's disk is lost with the disk. Copy it to another machine or a bucket after each run, for example with `rsync` over SSH, or with `rclone`:

<!-- e2e: skip, the test has no other host -->
```sh
sudo rsync -a /var/backups/davy/ backup@backup.example.com:davy/
```

Wherever it goes, only you should read it. To encrypt it on the way, pipe the stream through `age` and keep the key off this server:

<!-- e2e: skip, the test has no age key -->
```sh
sudo runuser -u davy -- davy backup --data /var/lib/davy - | age -r age1yourpublickey > "davy-$(date +%F).tar.zst.age"
```

### A restore drill

A backup is only as good as its restore. Once a month, check the newest backup and restore it next to the server, which keeps running:

```sh
latest="/var/backups/davy/$(sudo ls -1 /var/backups/davy | grep '^davy-.*\.tar\.zst$' | tail -n 1)"
sudo runuser -u davy -- davy backup verify "$latest"
sudo runuser -u davy -- davy restore --data /var/tmp/davy-drill "$latest"
sudo runuser -u davy -- davy issues --data /var/tmp/davy-drill
sudo rm -r /var/tmp/davy-drill
```

`verify` reads the whole file, checks every file in it against its checksum and prints which Davy took it. `restore` checks the same before it puts anything in place, and `davy issues` lists the issues the backup holds.

With cold logs in a bucket, the copy holds the key and stubs that name the running server's objects. The drill above is safe as it is: `verify`, `restore` and `davy issues` send nothing to the bucket, and `davy logs` on the copy only reads from it. Never start `davy serve` on the copy, as [Cold logs in a bucket](#cold-logs-in-a-bucket) explains.

### Restore

On the same host, stop the server, restore over its data, and start it again. `--replace` moves what the data directory held into `/var/lib/davy/.replaced-TIME-PID`, which you delete once the server runs well:

<!-- e2e: skip, the test keeps its data -->
```sh
sudo systemctl stop davy
sudo runuser -u davy -- davy restore --data /var/lib/davy --replace /var/backups/davy/davy-2026-11-28.tar.zst
sudo systemctl start davy
```

On a new host, follow steps 1 to 3, copy the backup over, run the same `davy restore` without `--replace` into the empty `/var/lib/davy`, skip steps 4 and 5, and go on with step 6. The token and the settings come from the backup. Restore refuses a directory a server runs on, and one that holds anything unless you pass `--replace`. It refuses a backup from a newer Davy than itself; one from an older Davy is upgraded when `davy serve` starts, as after an update. The server does not start while a restore runs. A restore stopped after it checked the backup, by a crash or a full disk, is finished by the next `davy restore` or `davy serve` on the directory, which says so.

## Cold logs in a bucket

Optional. Davy can move cold log files, days older than `--hot-days`, to an S3-compatible bucket on Cloudflare R2, Hetzner Object Storage, AWS S3, Backblaze B2 or MinIO. Searches read them from there by byte range, with the same results, and the disk keeps only a stub per file, its footer, about 45 bytes per MiB of logs in the file. Without these flags nothing changes. Ingest and searches of hot days never wait for the bucket. When it is down, files stay on the disk, where searches read them as before, and Davy tries again later. How it works is in [docs/design.md](design.md), "Object storage".

The store must honour conditional PUTs, `If-Match` and `If-None-Match: *`, which keep two servers from writing over each other's files. AWS S3 and Cloudflare R2 honour them; older MinIO releases may not. Davy checks it before it writes anything, and on a store that does not it uploads nothing and the doctor's check `cold store` fails and says so.

Give Davy a bucket, or a prefix in one, of its own. Turn off versioning and lifecycle rules on it: Davy deletes objects when retention cuts them, and a rule that deletes or moves objects takes logs that searches still read.

### On Cloudflare R2

1. In the Cloudflare dashboard, open **R2**, create a bucket such as `davy-logs`, and note the account ID shown on the R2 overview.
2. Under **Manage API tokens**, create an API token with **Object Read & Write** permission for that bucket only. Note its **Access Key ID** and **Secret Access Key**. They are shown once.
3. The endpoint is `https://ACCOUNT_ID.r2.cloudflarestorage.com` and the region is `auto`.

### On Hetzner Object Storage

1. In the Hetzner Cloud Console, create a bucket in a location such as `fsn1`, with private visibility.
2. Under **Security**, **S3 credentials**, generate credentials. Note the access key and the secret key. The secret is shown once. These credentials reach every bucket of the project, so give Davy a project of its own if other buckets matter.
3. The endpoint is `https://fsn1.your-objectstorage.com` and the region is `fsn1`, with your location in both.

### Turn it on

The key is `ACCESS_KEY_ID:SECRET` in a file only the davy user can read, never on a command line. As with the SMTP URL, ask the person to run this in their own terminal on the server, paste the key, press Enter and then Ctrl-D:

<!-- e2e: skip, the test has no bucket -->
```sh
sudo runuser -u davy -- sh -c 'umask 077 && cat > /var/lib/davy/cold-store-key'
```

Then add the flags to the service with a drop-in, here for R2. On Hetzner the endpoint and the region are the ones above:

<!-- e2e: skip, the test has no bucket -->
```sh
sudo mkdir -p /etc/systemd/system/davy.service.d
printf '%s\n' '[Service]' 'ExecStart=' \
  'ExecStart=/usr/local/bin/davy serve --data /var/lib/davy --cold-store s3://davy-logs/davy --cold-store-endpoint https://ACCOUNT_ID.r2.cloudflarestorage.com --cold-store-region auto' \
  | sudo tee /etc/systemd/system/davy.service.d/cold-store.conf > /dev/null
sudo systemctl daemon-reload
sudo systemctl restart davy
sudo runuser -u davy -- davy doctor --data /var/lib/davy
```

`s3://davy-logs/davy` is the bucket and a prefix under which Davy writes. Each cold file moves within a minute or so of its day turning cold. The doctor's check `cold store` writes, reads, lists and deletes a test object, checks conditional PUTs, says who holds the store's marker and how many files wait for their upload, and warns when one waited more than a day. Its check `cold` counts the files in the bucket. `davy logs`, `davy usage` and `davy doctor` read the store from `/var/lib/davy/logs/cold/remote.json` and the key file, so they take no flag.

Once a data directory has files in a bucket, `davy serve` refuses to start without `--cold-store`, or with another bucket or prefix, as its stubs would point nowhere. A backup holds the stubs and the key file but no object: the bucket is the copy of the cold files. Restored onto a new host with the same flags, the server searches the same objects.

The server holds a marker in the bucket while it uploads and deletes, so two servers never write there at once. Stopped cleanly, as by `systemctl restart davy`, it lets the marker go and takes it back at once when it starts. After a crash, `kill -9` or a power cut it let nothing go: started again, it uploads and deletes nothing until 15 minutes after its last renewal of the marker. A stop that cut an upload short, or came within 2 minutes of a write the store did not answer or answered with an error of its own (`5xx`), keeps the marker too, as that write may still land: the next start waits the same. Its cold files stay on the disk meanwhile, searched as before, and nothing is lost.

A restored copy shares the bucket with the server it came from. So does a copy of the data directory made file by file, with `rsync`, `cp -a`, a volume or VM snapshot or a copied Docker volume: unlike `davy backup` it carries `logs/cold/.holder`, the data directory's id in the marker, and each process adds an id of its own, so the two servers still tell each other apart. Start `davy serve` on a copy only to replace that server for good, and stop the old one first. The copy takes the marker over once the old server stopped: at once when it stopped cleanly, 15 minutes after its last renewal otherwise. A server that started while the other still renews waits, and tries again as soon as 15 minutes passed since the other's last renewal; while the other keeps renewing, it tries, and warns, ever less often, down to once an hour. One that finds its renewal refused stops writing, with a warning under "cold store" in Davy's own project. From then on it uploads into the same prefix and deletes the object of each file its own retention cuts, objects the old server may still read. The old server, started again, uploads and deletes nothing while the copy holds the marker. As `davy serve` refuses the copy without the flags or with another bucket or prefix, a restore drill serves nothing: [A restore drill](#a-restore-drill) checks a copy with commands that leave the bucket alone.

## A public status page

A status page shows the public the state of chosen monitors and the incidents and maintenance a person published. Make a page and give it a component per monitor; `davy monitor list --data /var/lib/davy` prints the monitor IDs:

<!-- e2e: skip, the test has no monitor -->
```sh
sudo runuser -u davy -- davy status page add acme --title "Acme" --host status.acme.com --data /var/lib/davy
sudo runuser -u davy -- davy status component add acme 3 --name API --data /var/lib/davy
```

Without `--host` the page is served under the public URL at `/status/acme`, with no change to the proxy. With `--host`, the page answers at `/` on that name, and that name reaches nothing else: the web UI, MCP, ingest and `/healthz` answer `404` there. Point the name at this server in DNS and add it to Caddy beside Davy's own block, then validate and reload as in step 7:

<!-- e2e: skip, the test has no public name -->
```sh
sudo cp -p /etc/caddy/Caddyfile /etc/caddy/Caddyfile.davy
sudo tee -a /etc/caddy/Caddyfile.davy > /dev/null <<'EOF'
status.acme.com {
	reverse_proxy 127.0.0.1:8000
}
EOF
sudo caddy validate --config /etc/caddy/Caddyfile.davy --adapter caddyfile && sudo mv /etc/caddy/Caddyfile.davy /etc/caddy/Caddyfile && sudo systemctl reload caddy
```

Davy picks the page by the `Host` header, which Caddy passes on unchanged. nginx replaces it with the upstream's name unless the `location` that proxies to Davy says:

```nginx
proxy_set_header Host $host;
```

The page, its `status.json` and its `feed.atom` send a strong `ETag` and a short `max-age` (30 s, 60 s for the feed), so browsers and a CDN in front take most of the reads. A proxy cache may keep them, keyed by `Host` and path, with `Accept-Encoding` as the response's `Vary` says. Never cache `/ui` or `/mcp`: they answer per person and per token.

Incidents, updates and maintenance start as drafts. `davy status incident`, `update` and `maintenance` write one on the server, show its preview and ask before they publish it; `--draft` keeps it for later. An agent writes drafts over MCP. A person cannot write a draft in the web UI yet: its Status page shows each draft's preview and publishes or discards it, and so do `davy status drafts`, `publish` and `discard`. An agent token publishes only after a person unlocked it with `davy token unlock NAME --publish`.

## Health checks

`/healthz` tells a supervisor, an uptime monitor or a load balancer whether the server serves: `200` with `{"status":"ok"}`, or `503` when the database does not answer within 2 s, a writer has been stuck for 2 minutes, or the store writer's last 3 writes failed on the disk, as on a full or read-only one, with `ok` or `fail` for `database`, `writer`, `log writer` and `trace writer`. It needs no credential, says nothing more, reuses its answer for a second and counts as no ingest, so polling it every few seconds costs nothing. A server under more ingest than it takes answers `429` to senders and stays healthy. `davy healthcheck` asks it without curl, on the address setup wrote, and exits 1 when the answer is not `200`:

```sh
sudo runuser -u davy -- davy healthcheck --data /var/lib/davy
```

It prints nothing when the server is healthy. Give it a URL, such as `davy healthcheck https://davy.example.com/healthz`, to ask through the proxy.

## Socket activation

Optional. With a systemd socket unit, systemd holds the listening socket and hands it to Davy, so during a restart or an upgrade connections wait in the socket's queue instead of being refused. Use the address `listen` in `/var/lib/davy/setup.json`, `127.0.0.1:8000` unless you changed it, so `davy healthcheck` and `davy doctor` still find the server. Stop the service first, as it holds that address:

```sh
sudo tee /etc/systemd/system/davy.socket > /dev/null <<'EOF'
[Unit]
Description=Davy's listening socket

[Socket]
ListenStream=127.0.0.1:8000

[Install]
WantedBy=sockets.target
EOF
sudo systemctl stop davy
sudo systemctl daemon-reload
sudo systemctl enable --now davy.socket
sudo systemctl start davy
sudo runuser -u davy -- davy healthcheck --data /var/lib/davy
```

The service unit stays as it is. `sudo journalctl -u davy -n 20` shows `serving on 127.0.0.1:8000, the socket systemd passed`. While the socket unit runs, Davy serves on its socket and not on `--listen`; to change the address, edit `ListenStream=` and `setup.json` together. Give the unit one `ListenStream=` and leave `Accept=` out: Davy refuses to start on more than one socket, or on a connection per process. `sudo systemctl disable --now davy.socket` and `sudo systemctl restart davy` go back to Davy binding the address itself.

## Ban password guessers

Optional. Davy waits longer after each wrong password for an e-mail, but limits per address are the job of the proxy or the firewall. Each wrong e-mail or password, each attempt refused while its e-mail waits, and each person the identity provider vouched for and Davy turned away is a line on stderr with the client's address right after `a sign-in from`, so `fail2ban` can ban an address that keeps failing. Behind a proxy on this machine the address is the visitor's only with `--trusted-proxy` (step 4); without it every line names `127.0.0.1`, and a ban would lock out everyone. The filter matches only these lines:

<!-- e2e: skip, the test container does not install fail2ban -->
```sh
sudo apt-get install -y fail2ban
sudo tee /etc/fail2ban/filter.d/davy.conf > /dev/null <<'EOF'
[INCLUDES]
before = common.conf

[Definition]
_daemon = davy
failregex = ^%(__prefix_line)slogin: a sign-in from <HOST> with a wrong e-mail or password$
            ^%(__prefix_line)slogin: a sign-in from <HOST> for an e-mail that waits after wrong passwords$
            ^%(__prefix_line)soidc: a sign-in from <HOST> through ".*" was refused \((?:unverified|domain|unknown|linked)\):
journalmatch = _SYSTEMD_UNIT=davy.service
EOF
sudo tee /etc/fail2ban/jail.d/davy.conf > /dev/null <<'EOF'
[davy]
enabled = true
backend = systemd
filter = davy
port = http,https
maxretry = 10
findtime = 10m
bantime = 1h
EOF
sudo systemctl restart fail2ban
sudo fail2ban-client status davy
```

`sudo fail2ban-regex systemd-journal[journalmatch=_SYSTEMD_UNIT=davy.service] davy` shows which lines of the journal the filter matches. The jail bans at the firewall of this machine, so it works when visitors reach Davy through a proxy on it; a proxy on another machine must ban there instead.

## Limits for senders you do not trust

A server only your own apps and people send to needs none of this. When others you do not control send to it, these flags of `davy serve` bound what they can cost. Add them to the `ExecStart` line with `sudo systemctl edit --full davy`, then `sudo systemctl restart davy`. `davy serve --help` lists every flag.

- `--max-error-retention-days N`, 1 to 36,500: no project keeps errors longer, whatever its own setting or `--error-retention-days` says. A setting above it stays stored, and `project_status`, the web UI and `davy project retention --max-error-retention-days N` show the days kept; `davy usage`, `davy doctor` and `davy compare` read the cap the last `davy serve` on the data directory started with, and take the same flag in its place. Without the flag a project may keep errors 36,500 days. Lowering it deletes the older errors within 10 s and for good.
- `--max-new-issues-per-hour N`, at least 1, 1,000 by default: the most new issues one project opens in an hour. An event that would open another is not stored and is counted as `davy_issue_cap` on the usage page and in `client_reports`; events of issues that exist are stored. The first event it keeps out in an hour sends an `issue.cap` notice to the project's channels. Lower it when a sender could make up fingerprints to fill the issue list and your alert channels.
- `--confirm-email-recipients`: a new e-mail channel gets no alert until its recipient opens the link the server mails it, which works for 24 hours. Turn it on when people other than you add channels, so no one can point the server's mail at an address that did not ask for it. `davy channel list` and `davy doctor` show the channels that wait, and `davy channel resend ID --data /var/lib/davy` has the server mail a new link and prints when, at most one an hour per mailbox and 20 an hour per server; a mail the SMTP server refused counts for neither. Channels that exist when you turn it on stay confirmed. Once on, the database remembers it: a later start without the flag keeps waiting channels waiting. `davy channel confirm ID --data /var/lib/davy` confirms one for an address you vouch for, and `davy channel confirm --all --data /var/lib/davy` confirms all of them and turns the asking off.

## Checks and channels for people you do not trust

By default HTTP checks, webhooks, Slack and Teams channels may connect to any address, this host and its network included, so a check can watch an internal service. PagerDuty, GitHub and Linear channels connect only to their own public hosts, whatever the flag says. When people you do not fully trust choose the URLs of checks and channels, add `--reach public` to the `ExecStart` line with `sudo systemctl edit --full davy`, then `sudo systemctl restart davy`. A unit written by `davy systemd-unit` of 0.4.0 or older lacks `AF_NETLINK`, which the server needs to read this host's addresses: add it to the `RestrictAddressFamilies=` line in the same edit, or write the unit again as in step 6 before you add the flag, or the server refuses to start with `--reach public needs the addresses of this host`. On a Mac, add `<string>--reach</string><string>public</string>` after `<string>serve</string>` in the `ProgramArguments` of `~/Library/LaunchAgents/davy.plist`, then run `launchctl bootout gui/$(id -u)/davy; for i in $(seq 70); do launchctl print gui/$(id -u)/davy >/dev/null 2>&1 || break; sleep 1; done; launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/davy.plist`, which waits for the old job to exit before it loads the new one. In Docker, append `--reach public` to the command after the image name, as in `docker run ... ghcr.io/ownhaus/davy serve --data /data --reach public`. Checks and deliveries then connect only to public addresses that are not this host's own: a URL whose host is a loopback, private, link-local or other address that is not public, or an address of one of this host's interfaces, a name that resolves to no such address or does not resolve at all, and a redirect a check follows to any of them fail with `address is not public`. Those requests also skip any proxy the environment names, as a proxy would resolve the name itself. `davy monitor add` and `davy channel add` still accept such a URL; it fails when the server runs it. Give `davy doctor` the same flag: `davy doctor --data /var/lib/davy --reach public` names the monitors and channels whose URL is such an address or `localhost`, by id. Doctor cannot see the flags of the running server, so it says which reach it was given; the server's log names its own at start.

TCP and DNS checks follow the same rule, and a DNS check also needs a public resolver. Without `--resolver` it asks the first `nameserver` of `/etc/resolv.conf`, which on most Linux hosts is a local cache such as `127.0.0.53`, so under `--reach public` every such check fails with `address is not public`. Give each DNS monitor a public resolver on port 53, such as `davy monitor edit ID --resolver 9.9.9.9 --data /var/lib/davy`, or your provider's. `davy doctor --reach public` names the DNS monitors whose resolver the flag refuses, with that fix.

This keeps checks off this host and its private networks, not off every machine behind your firewall. Other machines with public addresses, such as routed IPv6 neighbours in the same /64, stay reachable, and in a container Davy sees only the container's own interfaces, not the host's. Add an egress firewall rule for anything else Davy must not reach, such as a rule in the output chain of nftables that rejects packets from the `davy` user to those networks.

The SMTP server, the cold store and the OIDC issuer are yours and keep any address. Add `--confirm-email-recipients` too, so the same people cannot point the server's mail at strangers.

## Updating

Repeat steps 1 and 2 with the new version, then `sudo systemctl restart davy` and step 8. `davy version --json` prints the version, the database schema version it migrates to and the build, such as `x86_64-unknown-linux-musl`, so a script can check what it is about to run. On a Mac, restart with `launchctl kickstart -k "gui/$(id -u)/davy"`. The data directory and the token stay.

A release that migrates data says so in the [changelog](../CHANGELOG.md). Under systemd the server reports it is ready only once the migration is done, and systemd stops a start that takes longer than 90 s and starts it again from the beginning. Before such an upgrade of a large database, run `sudo systemctl edit davy` and add `TimeoutStartSec=15min` under `[Service]`.

A new version that changes the schema migrates the data the first time it opens it, and only while no other process has the database open. Restart the service before you run any other `davy` command with the new binary. Until then such a command waits 10 s, stops with an error that another process has the database open, and changes nothing. `sudo lsof /var/lib/davy/davy.sqlite` lists what holds it. Take a backup first, as in [Backups](#backups): an older Davy refuses migrated data, so a downgrade means restoring that backup with the new binary's `davy restore --replace`, then starting the old version. To back up before an update from 0.2.0 or older, which cannot pause for a backup, run `sudo systemctl stop davy` after step 2, then the backup with the new binary, then the restart.
