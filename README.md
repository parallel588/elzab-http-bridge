# Elzab HTTP receipt bridge

Standalone Windows-friendly local app that serves a receipt form over HTTP
and forwards the XML command to `ElzabRemotePrinter.exe` over TCP.

## Run

Build with Rust:

```sh
cargo build --release
```

On Windows, start `ElzabRemotePrinter.exe` first, then run:

```powershell
.\target\release\elzab-http-bridge.exe
```

Open <http://127.0.0.1:9000/test> in the browser. The root address redirects to
`/test`. The form can send a print command. The bridge listens only on
`127.0.0.1:9000` and forwards each command to `127.0.0.1:9999`. The
`ElzabRemotePrinter` configuration must contain the printer name entered in
the form.

The HTTP route is `POST /print`, with `Content-Type: application/xml`. It
accepts one UTF-8 `<command>...</command>` document up to 1 MiB and returns
the printer program's XML response. The bundled page uses this route and is
served by the bridge at `/test`. Its browser requests target
`http://127.0.0.1:9000` explicitly; a page hosted on another origin must be
allowed with `--allow-origin`.

The page checks `GET /status` every five seconds to show whether the HTTP
server is available and whether the bridge can open a TCP connection to
`127.0.0.1:9999`. The endpoint returns JSON with separate `http_server` and
`tcp_bridge` objects. It uses HTTP 200 when both components are available and
HTTP 503 when the TCP listener is unavailable.

This confirms that the
`ElzabRemotePrinter` TCP listener is reachable; it does not verify the printer's
serial connection or device status. The printer form also provides a button
that sends the `read_unique_number` XML command for the configured printer ID
and displays the response without printing a receipt.

The bridge handles CORS preflight requests for `POST /print`. By default, only
its own page origin (`http://127.0.0.1:9000`) is allowed. To allow a specific
web application, pass its origin when starting the bridge; repeat the option
to allow more than one origin:

```powershell
.\target\release\elzab-http-bridge.exe --allow-origin http://localhost:5173
```

```sh
./target/release/elzab-http-bridge --allow-origin https://example.com
```

To allow any website, explicitly use `--allow-origin "*"`. This lets every
website open in the browser send commands through the local bridge, so prefer
listing trusted origins when possible. The bridge does not allow credentials
or arbitrary request headers.

The page shows an automatically refreshed exchange journal above the print
form. It records the incoming HTTP source and received XML, the
`127.0.0.1:9999` TCP destination and sent command, and the printer response or
connection error. The journal keeps the latest 200 events in memory.

Open the bundled page at the address above rather than as a `file://` document.

## Safety

Submitting a receipt may print on a real fiscal device. Verify the printer
identifier, tax rate, item, and payment before confirming. The bridge does
not validate fiscal correctness or change the printer program's behavior.
