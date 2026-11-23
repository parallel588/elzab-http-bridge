use std::{
    error::Error,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
    time::{SystemTime, UNIX_EPOCH},
};

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const HTTP_ADDRESS: &str = "127.0.0.1:9000";
const DEFAULT_ALLOWED_ORIGIN: &str = "http://127.0.0.1:9000";
const PRINTER_ADDRESS: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
    9999,
);
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_END: &[u8] = b"</command>";
const MAX_LOG_ENTRIES: usize = 200;

type Logs = Arc<Mutex<Vec<String>>>;

#[derive(Debug, PartialEq, Eq)]
struct CorsPolicy {
    allowed_origins: Vec<String>,
    allow_any_origin: bool,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("HTTP bridge failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let cors_policy = parse_cors_policy(std::env::args().skip(1))?;
    let server = Server::http(HTTP_ADDRESS)?;
    let logs = Arc::new(Mutex::new(Vec::new()));
    println!("Open http://{HTTP_ADDRESS}/test to prepare a receipt.");
    if cors_policy.allow_any_origin {
        println!("CORS allowed from any origin.");
    } else {
        println!(
            "CORS allowed origins: {}",
            cors_policy.allowed_origins.join(", ")
        );
    }
    println!("Forwarding XML to {PRINTER_ADDRESS}.");
    add_log(
        &logs,
        "Application started",
        &[
            format!("HTTP UI: http://{HTTP_ADDRESS}/test"),
            format!("Printer TCP target: tcp://{PRINTER_ADDRESS}"),
        ],
    );

    for request in server.incoming_requests() {
        if let Err(error) = handle_request(request, &logs, &cors_policy) {
            eprintln!("Request failed: {error}");
        }
    }
    Ok(())
}

fn handle_request(
    mut request: Request,
    logs: &Logs,
    cors_policy: &CorsPolicy,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let cors_origin = cors_origin(&request, cors_policy);
    if !is_local_host(&request)
        || (header_value(&request, "Origin").is_some() && cors_origin.is_none())
    {
        log_http_request(&request, logs, "Rejected: origin is not local");
        return respond(
            request,
            StatusCode(403),
            "text/plain; charset=utf-8",
            "Request host or Origin is not allowed.".to_owned(),
            None,
            false,
        );
    }

    if request.method() == &Method::Options && request.url() == "/print" {
        let requested_method = header_value(&request, "Access-Control-Request-Method");
        let requested_headers =
            header_value(&request, "Access-Control-Request-Headers").unwrap_or_default();
        if header_value(&request, "Origin").is_none()
            || requested_method != Some("POST")
            || !requested_headers
                .split(',')
                .all(|header| header.trim().eq_ignore_ascii_case("content-type"))
        {
            log_http_request(&request, logs, "Rejected: invalid CORS preflight");
            return respond(
                request,
                StatusCode(403),
                "text/plain; charset=utf-8",
                "Only POST requests with the Content-Type header are allowed.".to_owned(),
                cors_origin.as_deref(),
                false,
            );
        }

        log_http_request(&request, logs, "Accepted: CORS preflight");
        return respond(
            request,
            StatusCode(204),
            "text/plain; charset=utf-8",
            String::new(),
            cors_origin.as_deref(),
            true,
        );
    }

    if request.method() == &Method::Get && request.url() == "/" {
        let mut response = Response::from_string(String::new()).with_status_code(StatusCode(302));
        response.add_header(
            Header::from_bytes(b"Location".as_slice(), b"/test".as_slice())
                .expect("static HTTP header is valid"),
        );
        response.add_header(
            Header::from_bytes(b"X-Content-Type-Options".as_slice(), b"nosniff".as_slice())
                .expect("static HTTP header is valid"),
        );
        if let Some(origin) = cors_origin.as_deref() {
            response.add_header(
                Header::from_bytes(b"Access-Control-Allow-Origin".as_slice(), origin.as_bytes())
                    .expect("validated origin is a valid HTTP header"),
            );
            response.add_header(
                Header::from_bytes(b"Vary".as_slice(), b"Origin".as_slice())
                    .expect("static HTTP header is valid"),
            );
        }
        request.respond(response)?;
        return Ok(());
    }

    if request.method() == &Method::Get && request.url() == "/test" {
        return respond(
            request,
            StatusCode(200),
            "text/html; charset=utf-8",
            include_str!("../web/receipt.html").to_owned(),
            cors_origin.as_deref(),
            false,
        );
    }

    if request.method() == &Method::Get && request.url() == "/logs" {
        let body = logs
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "log lock is poisoned"))?
            .join("\n");
        return respond(
            request,
            StatusCode(200),
            "text/plain; charset=utf-8",
            body,
            cors_origin.as_deref(),
            false,
        );
    }

    if request.method() == &Method::Get && request.url() == "/status" {
        return match check_tcp_connection(&PRINTER_ADDRESS, Duration::from_secs(3)) {
            Ok(()) => respond(
                request,
                StatusCode(200),
                "application/json; charset=utf-8",
                status_json(None),
                cors_origin.as_deref(),
                false,
            ),
            Err(error) => respond(
                request,
                StatusCode(503),
                "application/json; charset=utf-8",
                status_json(Some(&error)),
                cors_origin.as_deref(),
                false,
            ),
        };
    }

    if request.method() != &Method::Post || request.url() != "/print" {
        log_http_request(&request, logs, "Rejected: route not found");
        return respond(
            request,
            StatusCode(404),
            "text/plain; charset=utf-8",
            "Not found".to_owned(),
            cors_origin.as_deref(),
            false,
        );
    }

    let content_type = header_value(&request, "Content-Type").unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/xml"))
    {
        log_http_request(&request, logs, "Rejected: invalid Content-Type");
        return respond(
            request,
            StatusCode(415),
            "text/plain; charset=utf-8",
            "Content-Type must be application/xml.".to_owned(),
            cors_origin.as_deref(),
            false,
        );
    }

    let mut body = Vec::new();
    request
        .as_reader()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut body)?;
    if body.len() > MAX_REQUEST_BYTES {
        log_http_request(&request, logs, "Rejected: request is larger than 1 MiB");
        return respond(
            request,
            StatusCode(413),
            "text/plain; charset=utf-8",
            "XML request is larger than 1 MiB.".to_owned(),
            cors_origin.as_deref(),
            false,
        );
    }

    let command = match validate_command(&body) {
        Ok(command) => command,
        Err(message) => {
            log_http_request(&request, logs, &format!("Rejected: {message}"));
            return respond(
                request,
                StatusCode(400),
                "text/plain; charset=utf-8",
                message.to_owned(),
                cors_origin.as_deref(),
                false,
            );
        }
    };

    log_http_request(
        &request,
        logs,
        &format!(
            "Received XML ({} bytes):\n{}",
            body.len(),
            String::from_utf8_lossy(&body)
        ),
    );

    match forward_command(command) {
        Ok(reply) => {
            add_log(
                logs,
                "TCP data sent",
                &[
                    format!("Destination: tcp://{PRINTER_ADDRESS}"),
                    format!("Command ({} bytes):\n{command}", command.len()),
                ],
            );
            add_log(
                logs,
                "TCP response received",
                &[
                    format!("Source: tcp://{PRINTER_ADDRESS}"),
                    format!(
                        "Response ({} bytes):\n{}",
                        reply.len(),
                        String::from_utf8_lossy(&reply)
                    ),
                ],
            );
            respond(
                request,
                StatusCode(200),
                "application/xml; charset=utf-8",
                String::from_utf8_lossy(&reply).into_owned(),
                cors_origin.as_deref(),
                false,
            )
        }
        Err(error) => {
            add_log(
                logs,
                "TCP exchange failed",
                &[
                    format!("Destination: tcp://{PRINTER_ADDRESS}"),
                    format!("Command ({} bytes):\n{command}", command.len()),
                    format!("Error: {error}"),
                ],
            );
            respond(
                request,
                StatusCode(502),
                "text/plain; charset=utf-8",
                format!("Could not complete the printer TCP exchange: {error}"),
                cors_origin.as_deref(),
                false,
            )
        }
    }
}

fn is_local_host(request: &Request) -> bool {
    header_value(request, "Host") == Some(HTTP_ADDRESS)
}

fn cors_origin(request: &Request, policy: &CorsPolicy) -> Option<String> {
    let origin = header_value(request, "Origin")?;
    if policy.allow_any_origin {
        Some("*".to_owned())
    } else if policy
        .allowed_origins
        .iter()
        .any(|allowed| allowed == origin)
    {
        Some(origin.to_owned())
    } else {
        None
    }
}

fn parse_cors_policy(
    arguments: impl Iterator<Item = String>,
) -> Result<CorsPolicy, Box<dyn Error + Send + Sync>> {
    let mut allowed_origins = Vec::new();
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        if argument != "--allow-origin" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unknown argument: {argument}\nUsage: elzab-http-bridge [--allow-origin <origin>]..."),
            )
            .into());
        }
        let origin = arguments.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Missing origin after --allow-origin.",
            )
        })?;
        if origin == "*" {
            if !allowed_origins.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Wildcard origin cannot be combined with specific origins.",
                )
                .into());
            }
            return if arguments.next().is_none() {
                Ok(CorsPolicy {
                    allowed_origins: Vec::new(),
                    allow_any_origin: true,
                })
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Wildcard origin must be the only --allow-origin value.",
                )
                .into())
            };
        }
        if !is_valid_origin(&origin) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid origin: {origin}"),
            )
            .into());
        }
        if !allowed_origins.contains(&origin) {
            allowed_origins.push(origin);
        }
    }
    if allowed_origins.is_empty() {
        allowed_origins.push(DEFAULT_ALLOWED_ORIGIN.to_owned());
    }
    Ok(CorsPolicy {
        allowed_origins,
        allow_any_origin: false,
    })
}

fn is_valid_origin(origin: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https")
        && !authority.is_empty()
        && !authority.chars().any(|character| {
            character.is_whitespace() || matches!(character, '/' | '?' | '#' | '@')
        })
}

fn header_value<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

fn log_http_request(request: &Request, logs: &Logs, details: &str) {
    let source = request
        .remote_addr()
        .map(|address| address.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    add_log(
        logs,
        "HTTP request",
        &[
            format!("From: {source}"),
            format!("Method: {}", request.method()),
            format!("URL: {}", request.url()),
            format!("Host: {}", header_value(request, "Host").unwrap_or("-")),
            format!("Origin: {}", header_value(request, "Origin").unwrap_or("-")),
            format!(
                "Content-Type: {}",
                header_value(request, "Content-Type").unwrap_or("-")
            ),
            details.to_owned(),
        ],
    );
}

fn add_log(logs: &Logs, title: &str, details: &[String]) {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut entry = format!("========== [{timestamp}] {title} ==========");
    for detail in details {
        entry.push('\n');
        entry.push_str(detail);
    }

    if let Ok(mut entries) = logs.lock() {
        entries.push(entry);
        if entries.len() > MAX_LOG_ENTRIES {
            let excess = entries.len() - MAX_LOG_ENTRIES;
            entries.drain(..excess);
        }
    }
}

fn respond(
    request: Request,
    status: StatusCode,
    content_type: &str,
    body: String,
    cors_origin: Option<&str>,
    preflight: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut response = Response::from_string(body).with_status_code(status);
    response.add_header(
        Header::from_bytes(b"Content-Type".as_slice(), content_type.as_bytes())
            .expect("static HTTP header is valid"),
    );
    response.add_header(
        Header::from_bytes(b"X-Content-Type-Options".as_slice(), b"nosniff".as_slice())
            .expect("static HTTP header is valid"),
    );
    if let Some(origin) = cors_origin {
        response.add_header(
            Header::from_bytes(b"Access-Control-Allow-Origin".as_slice(), origin.as_bytes())
                .expect("validated origin is a valid HTTP header"),
        );
        let vary = if preflight {
            b"Origin, Access-Control-Request-Method, Access-Control-Request-Headers".as_slice()
        } else {
            b"Origin".as_slice()
        };
        response.add_header(
            Header::from_bytes(b"Vary".as_slice(), vary).expect("static HTTP header is valid"),
        );
    }
    if preflight {
        response.add_header(
            Header::from_bytes(
                b"Access-Control-Allow-Methods".as_slice(),
                b"POST".as_slice(),
            )
            .expect("static HTTP header is valid"),
        );
        response.add_header(
            Header::from_bytes(
                b"Access-Control-Allow-Headers".as_slice(),
                b"Content-Type".as_slice(),
            )
            .expect("static HTTP header is valid"),
        );
        response.add_header(
            Header::from_bytes(b"Access-Control-Max-Age".as_slice(), b"600".as_slice())
                .expect("static HTTP header is valid"),
        );
    }
    request.respond(response)?;
    Ok(())
}

fn check_tcp_connection(address: &SocketAddr, timeout: Duration) -> io::Result<()> {
    TcpStream::connect_timeout(address, timeout).map(drop)
}

fn status_json(tcp_error: Option<&io::Error>) -> String {
    match tcp_error {
        None => format!(
            r#"{{"http_server":{{"status":"available","address":"{}"}},"tcp_bridge":{{"status":"available","address":"{}"}}}}"#,
            HTTP_ADDRESS, PRINTER_ADDRESS
        ),
        Some(error) => format!(
            r#"{{"http_server":{{"status":"available","address":"{}"}},"tcp_bridge":{{"status":"unavailable","address":"{}","error":"{}"}}}}"#,
            HTTP_ADDRESS,
            PRINTER_ADDRESS,
            json_escape(&error.to_string())
        ),
    }
}

fn json_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn validate_command(body: &[u8]) -> Result<&str, &'static str> {
    let command = std::str::from_utf8(body).map_err(|_| "Request body must be UTF-8 XML.")?;
    let command = command.trim();
    let lower_case = command.to_ascii_lowercase();

    if lower_case.contains("<!doctype") || lower_case.contains("<!entity") {
        return Err("DTD and entity declarations are not allowed.");
    }
    if !command.starts_with("<command>")
        || !command.ends_with("</command>")
        || command.matches("</command>").count() != 1
    {
        return Err("Request must contain exactly one <command>...</command> XML document.");
    }

    Ok(command)
}

fn forward_command(command: &str) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&PRINTER_ADDRESS, Duration::from_secs(3))?;
    stream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.write_all(command.as_bytes())?;
    stream.flush()?;

    let mut reply = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let bytes_read = stream.read(&mut buffer)?;
        if bytes_read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "printer closed the connection before completing its XML response",
            ));
        }
        if reply.len() + bytes_read > MAX_RESPONSE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "printer response is larger than 1 MiB",
            ));
        }

        reply.extend_from_slice(&buffer[..bytes_read]);
        if reply
            .windows(COMMAND_END.len())
            .any(|window| window == COMMAND_END)
        {
            return Ok(reply);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CorsPolicy, check_tcp_connection, parse_cors_policy, status_json, validate_command,
    };
    use std::{
        io,
        net::{SocketAddr, TcpListener},
        time::Duration,
    };

    #[test]
    fn accepts_one_utf8_command_with_surrounding_whitespace() {
        assert_eq!(
            validate_command(" \n<command><read_unique_number /></command>\n".as_bytes()),
            Ok("<command><read_unique_number /></command>")
        );
    }

    #[test]
    fn reports_tcp_listener_reachability() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();

        assert!(check_tcp_connection(&address, Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn status_json_reports_http_and_tcp_health() {
        let available = status_json(None);
        assert!(available.contains(r#"http_server":{"status":"available""#));
        assert!(available.contains(r#"tcp_bridge":{"status":"available""#));

        let unavailable = status_json(Some(&io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "connection refused",
        )));
        assert!(unavailable.contains(r#"http_server":{"status":"available""#));
        assert!(unavailable.contains(r#"tcp_bridge":{"status":"unavailable""#));
        assert!(unavailable.contains("connection refused"));
    }

    #[test]
    fn rejects_multiple_commands_and_dtds() {
        assert!(validate_command(b"<command></command><command></command>").is_err());
        assert!(validate_command(b"<!DOCTYPE command><command></command>").is_err());
    }

    #[test]
    fn allows_configuring_origins_and_explicit_wildcard() {
        let specific_origins = parse_cors_policy(
            [
                "--allow-origin",
                "http://localhost:5173",
                "--allow-origin",
                "https://example.com",
            ]
            .map(str::to_owned)
            .into_iter(),
        )
        .unwrap();
        assert_eq!(
            specific_origins,
            CorsPolicy {
                allowed_origins: vec![
                    "http://localhost:5173".to_owned(),
                    "https://example.com".to_owned()
                ],
                allow_any_origin: false
            }
        );

        let any_origin =
            parse_cors_policy(["--allow-origin", "*"].map(str::to_owned).into_iter()).unwrap();
        assert!(any_origin.allow_any_origin);
    }

    #[test]
    fn rejects_invalid_and_mixed_wildcard_origins() {
        assert!(
            parse_cors_policy(
                ["--allow-origin", "https://example.com/path"]
                    .map(str::to_owned)
                    .into_iter()
            )
            .is_err()
        );
        assert!(
            parse_cors_policy(
                [
                    "--allow-origin",
                    "*",
                    "--allow-origin",
                    "http://localhost:5173"
                ]
                .map(str::to_owned)
                .into_iter()
            )
            .is_err()
        );
    }
}
