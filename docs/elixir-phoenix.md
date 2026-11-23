# Deploying Elixir/Phoenix Apps

Vela supports Phoenix apps out of the box via BEAM releases.

## Build a Release

In your Phoenix project:

```bash
# Install dependencies and compile
MIX_ENV=prod mix deps.get
MIX_ENV=prod mix compile

# Build assets (if using esbuild/tailwind)
MIX_ENV=prod mix assets.deploy

# Build the release
MIX_ENV=prod mix release
```

This creates a self-contained release in `_build/prod/rel/my_app/` that includes the BEAM runtime. No Erlang or Elixir installation needed on the server.

## Vela.toml

```toml
[app]
name = "my-app"
domain = "my-app.example.com"

[deploy]
server = "root@your-server.example.com"
type = "beam"
binary = "bin/server"
health = "/health"
strategy = "sequential"    # Recommended for SQLite apps
drain = 10

[env]
DATABASE_PATH = "${data_dir}/my-app.db"
SECRET_KEY_BASE = "${secret:SECRET_KEY_BASE}"
PHX_HOST = "my-app.example.com"
PHX_SERVER = "true"
```

Key points:
- **`type = "beam"`** tells Vela this is a BEAM release, started with `bin/server start`
- **`strategy = "sequential"`** avoids two instances fighting over the SQLite database
- **`PHX_SERVER = "true"`** ensures the Phoenix endpoint starts (not just the app)

## Set Secrets

```bash
mix phx.gen.secret | vela secret set my-app SECRET_KEY_BASE
```

The value goes over stdin, so it never appears in a command line on your laptop or the server.

## Deploy

```bash
MIX_ENV=prod mix release
vela deploy ./_build/prod/rel/my_app
```

## Health Check

Add a health check route to your router:

```elixir
# lib/my_app_web/router.ex
scope "/health", MyAppWeb do
  get "/", HealthController, :index
end
```

```elixir
# lib/my_app_web/controllers/health_controller.ex
defmodule MyAppWeb.HealthController do
  use MyAppWeb, :controller

  def index(conn, _params) do
    send_resp(conn, 200, "ok")
  end
end
```

Or as a simple plug:

```elixir
# lib/my_app_web/endpoint.ex
plug :health_check

defp health_check(%{request_path: "/health"} = conn, _opts) do
  conn |> send_resp(200, "ok") |> halt()
end
defp health_check(conn, _opts), do: conn
```

## Listening on the Right Port

Vela sets the `PORT` environment variable. Configure your endpoint to use it:

```elixir
# config/runtime.exs
config :my_app, MyAppWeb.Endpoint,
  http: [port: System.get_env("PORT") |> String.to_integer()],
  server: true
```

## SQLite with Ecto

Point your repo at the persistent data directory:

```elixir
# config/runtime.exs
config :my_app, MyApp.Repo,
  database: System.get_env("DATABASE_PATH", "my_app.db")
```

Set `DATABASE_PATH` in your `Vela.toml`:

```toml
[env]
DATABASE_PATH = "${data_dir}/my-app.db"
```

The `data/` directory persists across deploys. Your database is safe.

### Migrations

Use Vela's `pre_start` deploy hook to run migrations before the new instance starts. If the migration fails, the deploy aborts and the old instance stays running.

```toml
[deploy]
pre_start = "bin/my_app eval 'MyApp.Release.migrate()'"
```

Define the release module:

```elixir
defmodule MyApp.Release do
  def migrate do
    for repo <- Application.fetch_env!(:my_app, :ecto_repos) do
      {:ok, _, _} = Ecto.Migrator.with_repo(repo, &Ecto.Migrator.run(&1, :up, all: true))
    end
  end
end
```

The hook runs with the same environment as your app (`DATABASE_PATH`, secrets, etc.), so Ecto connects to the right database.

## Postgres with Services

Instead of managing Postgres yourself, declare it in your `Vela.toml`:

```toml
[services.postgres]
version = "17"
databases = ["my_app_prod"]
```

Vela installs PostgreSQL on the server, creates the database and user, and injects `DATABASE_URL` into your app automatically. No manual setup needed.

Configure your repo to use it:

```elixir
# config/runtime.exs
config :my_app, MyApp.Repo,
  url: System.get_env("DATABASE_URL")
```

## NATS with Services

For apps that use NATS messaging:

```toml
[services.nats]
version = "2.10"
jetstream = true
```

Vela downloads, configures, and supervises a NATS server. `NATS_URL` is injected into your app.

## Remote Builds

Build your Elixir release on the server instead of locally:

```toml
[build]
remote = true
command = """
mix deps.get --only prod
MIX_ENV=prod mix compile
MIX_ENV=prod mix assets.deploy
MIX_ENV=prod mix release
"""

[build.env]
MIX_ENV = "prod"
```

With remote builds, you don't pass an artifact — just run `vela deploy`. Source is uploaded via `git archive` and built on the server.

This is useful when you don't have the BEAM installed locally or when the server architecture differs from your laptop.

## Client IP and Scheme

The Vela proxy sends the original `Host` plus `X-Forwarded-For`, `X-Real-IP`, `X-Forwarded-Proto` and `X-Forwarded-Host`, and drops any of these the client sent (see [Architecture](architecture.md#forwarding-headers)). To use them:

```elixir
# lib/my_app_web/endpoint.ex, before Plug.Session and your router
plug Plug.RewriteOn, [:x_forwarded_proto, :x_forwarded_host]
plug RemoteIp   # {:remote_ip, "~> 1.2"}; conn.remote_ip becomes the client
```

Behind Cloudflare, use `plug RemoteIp, headers: ["cf-connecting-ip"]` instead (see [Cloudflare](cloudflare.md#real-ip-headers)).

## Many SQLite Files

Apps inherit the daemon's open-file limit, 65536 by default. If you keep many databases open (one per tenant, say), raise it in `/etc/vela/server.toml`, then run `sudo vela setup` and `sudo systemctl restart vela`:

```toml
[limits]
nofile = 131072
```

Vela's scheduled backup copies `data/` while the app runs and cannot checkpoint SQLCipher files. For data like that, set `[backup] app_data = false` in `Vela.toml` and back up from inside the app (see [Configuration](configuration.md#limits-of-the-app-data-backup)).

## Tips

- **WAL mode**: Enable SQLite WAL mode for better concurrent read performance. Set `journal_mode: :wal` in your repo config.
- **Graceful shutdown**: Phoenix handles `SIGTERM` by default. Vela sends `SIGTERM` during drain.
- **Logs**: `vela logs my-app -f` tails the app's stdout/stderr via journald.
