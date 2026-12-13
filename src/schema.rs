use serde_json::{Value, json};

use crate::error;

fn field(name: &str, kind: &str) -> Value {
    json!({"name": name, "type": kind})
}
fn array_field(name: &str, item_kind: &str) -> Value {
    json!({"name": name, "type": "array", "items": {"type": item_kind}})
}
fn nullable_field(name: &str, kind: &str) -> Value {
    json!({"name": name, "type": kind, "nullable": true})
}
fn nullable_array_field(name: &str, item_kind: &str) -> Value {
    json!({"name": name, "type": "array", "items": {"type": item_kind}, "nullable": true})
}
fn object_field(name: &str, nullable: bool, description: &str, fields: Vec<Value>) -> Value {
    json!({"name": name, "type": "object", "nullable": nullable, "description": description, "fields": fields})
}
fn described(mut field: Value, description: &str) -> Value {
    field["description"] = json!(description);
    field
}
fn debugging_setup() -> Value {
    object_field(
        "debugging_setup",
        true,
        "Managed connection commands, available when no endpoint listens. Restart commands require confirmation and pass debugging flags only to the Teams launch; recover clears an interrupted setup; clear-flags removes debugging flags from the user-wide WebView2 setting after confirmation",
        vec![
            described(
                field("shell", "string"),
                "zsh, bash, wsl or powershell: where the commands run",
            ),
            field("open", "string"),
            field("close", "string"),
        ],
    )
}
fn sender() -> Value {
    object_field(
        "from",
        true,
        "Sender; null for system events",
        vec![object_field(
            "user",
            true,
            "The sending user",
            vec![
                field("id", "string"),
                nullable_field("displayName", "string"),
            ],
        )],
    )
}
fn body() -> Value {
    object_field(
        "body",
        false,
        "Message content",
        vec![
            json!({"name": "contentType", "type": "string", "enum": ["text", "html"]}),
            field("content", "string"),
        ],
    )
}
fn arg(name: &str, kind: &str, description: &str) -> Value {
    json!({"name": name, "type": kind, "description": description})
}
fn required_arg(name: &str, kind: &str, description: &str) -> Value {
    json!({"name": name, "type": kind, "description": description, "required": true})
}

fn single(name: &str, description: &str, effects: &str, fields: Vec<Value>) -> Value {
    json!({"name": name, "description": description, "effects": effects, "cardinality": "single", "output_fields": fields})
}

fn paged(name: &str, description: &str, fields: Vec<Value>) -> Value {
    json!({
        "name": name, "description": description, "effects": "read_only", "cardinality": "unbounded",
        "pagination": {"style": "cursor", "cursor_field": "next_cursor", "cursor_arg": "--cursor", "limit_arg": "--limit"},
        "fields_arg": "--fields",
        "args": [
            {"name": "--limit", "type": "integer", "default": 50, "x-minimum": 1, "x-maximum": 50, "description": "Maximum records in this page; a Graph page continued with --cursor keeps the size of the call that started it"},
            arg("--cursor", "string", "Opaque next_cursor value from the previous page; omit for the newest page"),
            arg("--fields", "string", "Comma-separated top-level output fields to keep; unknown names are omitted")
        ],
        "output_fields": fields
    })
}

fn offset_paged(name: &str, description: &str, fields: Vec<Value>) -> Value {
    json!({
        "name": name, "description": description, "effects": "read_only", "cardinality": "unbounded",
        "pagination": {"style": "offset", "offset_arg": "--offset", "limit_arg": "--limit"},
        "fields_arg": "--fields",
        "args": [
            {"name": "--limit", "type": "integer", "default": 50, "x-minimum": 1, "x-maximum": 100, "description": "Maximum records in this page"},
            {"name": "--offset", "type": "integer", "default": 0, "x-minimum": 0, "description": "Number of records to skip; use next_offset from the previous page"},
            arg("--fields", "string", "Comma-separated top-level output fields to keep; unknown names are omitted")
        ],
        "output_fields": fields
    })
}

fn conversation_args() -> Vec<Value> {
    vec![
        json!({"name": "--chat", "type": "string", "x-conflicts": ["--team", "--channel"], "description": "Chat ID from chats list; give this, or --team with --channel"}),
        json!({"name": "--team", "type": "string", "x-requires": ["--channel"], "description": "Team ID (Graph only)"}),
        json!({"name": "--channel", "type": "string", "x-requires": ["--team"], "description": "Channel ID within --team (Graph only)"}),
    ]
}

/// Error kinds each command can return, beyond `invalid_input` and `unexpected_error`,
/// which every command can.
fn command_errors(name: &str) -> &'static [&'static str] {
    const GRAPH_READ: &[&str] = &[
        "auth",
        "permission_denied",
        "not_found",
        "rate_limit",
        "api_error",
        "unsupported",
    ];
    const CONVERSATION_READ: &[&str] = &[
        "auth",
        "permission_denied",
        "not_found",
        "rate_limit",
        "api_error",
        "unsupported",
        "desktop_error",
    ];
    match name {
        "init" => &[
            "auth",
            "tty_required",
            "confirmation_required",
            "unsupported",
            "desktop_error",
        ],
        "auth login" => &["auth", "tty_required", "unsupported"],
        "auth logout" => &["unsupported"],
        "auth status" => &["auth", "rate_limit", "api_error", "desktop_error"],
        "profile remove" => &["confirmation_required"],
        "whoami" | "list" | "channels list" => GRAPH_READ,
        "chats list"
        | "messages list"
        | "messages search"
        | "messages recordings"
        | "people search" => CONVERSATION_READ,
        "messages send" | "chats create" => &[
            "auth",
            "read_only",
            "permission_denied",
            "not_found",
            "rate_limit",
            "api_error",
            "confirmation_required",
            "unconfirmed",
            "unsupported",
            "desktop_error",
        ],
        "messages status" => &["unsupported", "desktop_error"],
        "desktop status"
        | "desktop supervise"
        | "desktop personal-session"
        | "desktop work-session" => &["desktop_error", "unsupported"],
        "desktop login" | "desktop connect" | "desktop disconnect" | "desktop recover" => {
            &["desktop_error", "unsupported", "confirmation_required"]
        }
        "tui" => &["tty_required"],
        "doctor" => &["unhealthy"],
        "schema" => &["not_found"],
        _ => &[],
    }
}

fn example(name: &str) -> Value {
    let (args, stdin): (&[&str], Option<&str>) = match name {
        "init" => (&["init", "--no-login"], None),
        "auth login" => (&["auth", "login", "--device-code"], None),
        "auth logout" => (&["auth", "logout"], None),
        "auth status" => (&["auth", "status", "--offline"], None),
        "profile list" => (&["profile", "list"], None),
        "profile use" => (&["profile", "use", "work"], None),
        "profile remove" => (&["profile", "remove", "old", "--yes"], None),
        "config show" => (&["config", "show"], None),
        "config path" => (&["config", "path"], None),
        "whoami" => (&["whoami"], None),
        "list" => (&["list", "--limit", "20"], None),
        "channels list" => (&["channels", "list", "TEAM_ID"], None),
        "chats list" => (
            &[
                "chats",
                "list",
                "--limit",
                "20",
                "--fields",
                "id,topic,lastUpdatedDateTime",
            ],
            None,
        ),
        "people search" => (&["people", "search", "Alex", "--limit", "20"], None),
        "chats create" => (
            &["chats", "create", "--recipient", "PERSON_ID", "--yes"],
            None,
        ),
        "messages list" => (
            &["messages", "list", "--chat", "CHAT_ID", "--limit", "20"],
            None,
        ),
        "messages search" => (&["messages", "search", "release", "--limit", "25"], None),
        "messages recordings" => (
            &[
                "messages",
                "recordings",
                "--chat",
                "CHAT_ID",
                "--limit",
                "50",
            ],
            None,
        ),
        "messages send" => (
            &[
                "messages", "send", "--chat", "CHAT_ID", "--body", "-", "--yes",
            ],
            Some("On it."),
        ),
        "messages status" => (
            &[
                "messages",
                "status",
                "--chat",
                "CHAT_ID",
                "--client-message-id",
                "100000000000000001",
            ],
            None,
        ),
        "desktop chat-port" => (&["desktop", "chat-port", "--yes"], None),
        "desktop supervise" => (&["desktop", "supervise"], Some("")),
        "desktop work-session" => (
            &["desktop", "work-session", "--json", "--yes"],
            Some("{\"op\":\"close\"}\n"),
        ),
        "desktop personal-session" => (
            &["desktop", "personal-session", "--json", "--yes"],
            Some("{\"op\":\"close\"}\n"),
        ),
        "desktop status" => (&["desktop", "status", "--port", "9222"], None),
        "desktop login" => (
            &["desktop", "login", "--desktop-client", "browser", "--yes"],
            None,
        ),
        "desktop connect" => (&["desktop", "connect", "--port", "9222", "--yes"], None),
        "desktop disconnect" => (&["desktop", "disconnect", "--port", "9222", "--yes"], None),
        "desktop recover" => (&["desktop", "recover", "--port", "9222"], None),
        "tui" => (&["tui", "--demo", "--snapshot"], None),
        "doctor" => (&["doctor", "--offline"], None),
        "capabilities" => (&["capabilities"], None),
        "schema" => (&["schema", "--command", "messages send"], None),
        "completions" => (&["completions", "bash"], None),
        _ => return Value::Null,
    };
    let mut value = json!({"args": args});
    if let Some(stdin) = stdin {
        value["stdin"] = json!(stdin);
    }
    value
}

pub fn generate(command_filter: Option<&str>) -> Value {
    let identity = vec![
        field("id", "string"),
        field("displayName", "string"),
        field("userPrincipalName", "string"),
        nullable_field("mail", "string"),
    ];
    let mut commands = vec![
        {
            let mut value = single(
                "init",
                "Guided account setup in a terminal without connection flags; otherwise configure a Graph or experimental desktop profile. Browser setup verifies a chat read; native setup may restart Teams after confirmation",
                "non_idempotent",
                vec![
                    field("profile", "string"),
                    field("backend", "string"),
                    field("config_path", "string"),
                    nullable_field("signed_in", "boolean"),
                    field("client_id", "string"),
                    field("tenant", "string"),
                    field("channel_history_requested", "boolean"),
                    nullable_field("credential_store", "string"),
                    nullable_field("pass_store_dir", "string"),
                    field("read_only", "boolean"),
                    nullable_field("desktop_port", "integer"),
                    nullable_field("desktop_account", "string"),
                    nullable_field("desktop_client", "string"),
                    nullable_field("browser_auto_start", "boolean"),
                    nullable_field("endpoint_available", "boolean"),
                    nullable_field("connection", "object"),
                    field("session_verified", "boolean"),
                    nullable_field("send_capability_verified", "boolean"),
                    nullable_field("teams_restarted", "boolean"),
                    nullable_field("browser_started", "boolean"),
                    nullable_field("chat_list_empty", "boolean"),
                ],
            );
            value["args"] = json!([
                {"name":"--backend","type":"string","enum":["graph","desktop"],"default":"graph","description":"Connection method; default Graph in scripts, guided account selection in a terminal with no connection flags"},
                {"name":"--desktop-port","type":"integer","description":"Loopback endpoint port (desktop only; native/browser default 9222, browser-core default 9223; dedicated uses this number only for profile storage)","x-minimum":1024,"x-maximum":65535},
                {"name":"--desktop-client","type":"string","enum":["native","browser","browser-core","on-demand","dedicated"],"default":"native","description":"Native Teams, a full browser, on-demand chats (browser-core alias), or live chats in a dedicated browser"},
                {"name":"--desktop-account","type":"string","enum":["auto","personal","work-school"],"default":"auto","description":"Select the Teams account surface; defaults to personal for browser-core, on-demand and dedicated, auto otherwise; multiple cached accounts remain unsupported"},
                arg(
                    "--client-id",
                    "string",
                    "Override the maintained teams-cli public-client application ID"
                ),
                arg("--tenant", "string", "Tenant ID, domain, or organizations"),
                arg(
                    "--no-login",
                    "boolean",
                    "Save configuration without sign-in or contacting Teams"
                ),
                {"name":"--credential-store","type":"string","enum":["native","pass"],"description":"Graph only: OS credential store (Windows DPAPI under WSL) or an initialized GPG-encrypted pass store. Saved per profile; existing profiles keep their choice"},
                arg("--pass-store-dir", "string", "Existing pass directory (Graph/pass only); resolved to an absolute path and saved per profile"),
                arg("--device-code", "boolean", "Use device-code sign-in"),
                arg(
                    "--channel-history",
                    "boolean",
                    "Request admin-consented channel-history access"
                ),
                {"name":"--read-only","type":"boolean","x-conflicts":["--allow-send"],"description":"Block remote write operations"},
                {"name":"--allow-send","type":"boolean","x-requires":{"--backend":"desktop"},"x-conflicts":["--read-only"],"description":"Allow a desktop profile to send chat messages (desktop profiles are read-only otherwise)"},
                {"name":"--auto-start","type":"boolean","x-requires":{"--backend":"desktop"},"description":"Opt in to reopening a dedicated browser when the interactive inbox starts; never applies to native Teams or CLI read commands"}
            ]);
            value["confirmation_bypass_arg"] = json!("--yes");
            value
        },
        {
            let mut value = single(
                "auth login",
                "Sign in with delegated Microsoft OAuth and protect credentials in the profile's saved credential store",
                "idempotent",
                vec![
                    field("profile", "string"),
                    field("expires_at", "integer"),
                    nullable_field("scope", "string"),
                    field("channel_history_requested", "boolean"),
                ],
            );
            value["args"] = json!([
                arg(
                    "--device-code",
                    "boolean",
                    "Use device-code sign-in for headless and remote environments"
                ),
                arg(
                    "--channel-history",
                    "boolean",
                    "Request admin-consented channel-history access"
                )
            ]);
            value
        },
        single(
            "auth logout",
            "Remove locally stored delegated credentials",
            "idempotent",
            vec![field("profile", "string"), field("signed_in", "boolean")],
        ),
        {
            let mut value = single(
                "auth status",
                "Verify authentication and inspect credential state",
                "read_only",
                vec![
                    field("profile", "string"),
                    field("configured", "boolean"),
                    field("backend", "string"),
                    nullable_field("signed_in", "boolean"),
                    nullable_field("credential_store", "string"),
                    nullable_field("credential_error", "string"),
                    field("verified", "boolean"),
                    nullable_field("identity", "object"),
                    field("config_path", "string"),
                    field("read_only", "boolean"),
                    nullable_array_field("granted_scopes", "string"),
                    nullable_field("channel_history", "boolean"),
                    nullable_field("endpoint_available", "boolean"),
                    nullable_field("connection", "object"),
                    field("session_verified", "boolean"),
                ],
            );
            value["args"] = json!([arg(
                "--offline",
                "boolean",
                "Inspect local state without contacting Graph or the desktop endpoint"
            )]);
            value
        },
        single(
            "profile list",
            "List configured profiles and identify the active one",
            "read_only",
            vec![
                json!({"name": "items", "type": "array", "items": {"type": "object", "fields": [
                    field("name", "string"),
                    field("active", "boolean"),
                    json!({"name": "backend", "type": "string", "enum": ["graph", "desktop"]}),
                    field("client_id", "string"),
                    field("tenant", "string"),
                    field("read_only", "boolean")
                ]}}),
                field("total", "integer"),
            ],
        ),
        {
            let mut value = single(
                "profile use",
                "Select the default profile for future commands",
                "idempotent",
                vec![field("profile", "string"), field("active", "boolean")],
            );
            value["args"] = json!([required_arg("name", "string", "Profile name")]);
            value
        },
        {
            let mut value = single(
                "profile remove",
                "Remove a profile and its stored credential",
                "idempotent",
                vec![field("profile", "string"), field("removed", "boolean")],
            );
            value["args"] = json!([required_arg("name", "string", "Profile name")]);
            value["confirmation_bypass_arg"] = json!("--yes");
            value
        },
        single(
            "config show",
            "Print the resolved profile without credentials",
            "read_only",
            vec![
                field("profile", "string"),
                field("backend", "string"),
                nullable_field("desktop_port", "integer"),
                nullable_field("desktop_account", "string"),
                nullable_field("desktop_client", "string"),
                field("browser_auto_start", "boolean"),
                nullable_field("credential_store", "string"),
                nullable_field("pass_store_dir", "string"),
                field("client_id", "string"),
                field("tenant", "string"),
                field("read_only", "boolean"),
                field("config_path", "string"),
            ],
        ),
        single(
            "config path",
            "Print the absolute configuration file path",
            "read_only",
            vec![],
        ),
        single(
            "whoami",
            "Show the signed-in Microsoft 365 identity",
            "read_only",
            identity,
        ),
        offset_paged(
            "list",
            "List teams joined by the signed-in user",
            vec![
                field("id", "string"),
                field("displayName", "string"),
                nullable_field("description", "string"),
            ],
        ),
        {
            let mut value = offset_paged(
                "channels list",
                "List channels in a team",
                vec![
                    field("id", "string"),
                    field("displayName", "string"),
                    nullable_field("description", "string"),
                    field("membershipType", "string"),
                ],
            );
            value["args"]
                .as_array_mut()
                .unwrap()
                .insert(0, required_arg("team", "string", "Team ID"));
            value
        },
        {
            let mut value = single(
                "people search",
                "Find up to 50 verified people by name or email; refine the query when truncated; never sends or creates a chat",
                "read_only",
                vec![
                    field("id", "string"),
                    field("displayName", "string"),
                    nullable_field("email", "string"),
                    field("source", "string"),
                ],
            );
            value["cardinality"] = json!("bounded");
            value["args"] = json!([
                {"name":"query","type":"string","required":true,"x-min-length":2,"x-max-length":256,"description":"Name or email prefix; 2–256 characters, no control characters"},
                {"name":"--limit","type":"integer","default":20,"x-minimum":1,"x-maximum":50,"description":"Maximum matching people; refine the query for more specific results"}
            ]);
            value
        },
        {
            let mut value = single(
                "chats create",
                "Create or reuse a one-to-one conversation with a verified person; requires a writable profile and confirmation; sends no message",
                "idempotent",
                vec![
                    field("id", "string"),
                    field("chatType", "string"),
                    nullable_field("topic", "string"),
                    nullable_field("source", "string"),
                ],
            );
            value["args"] = json!([required_arg(
                "--recipient",
                "string",
                "Exact person ID from people search in the same profile"
            )]);
            value["confirmation_bypass_arg"] = json!("--yes");
            value
        },
        paged(
            "chats list",
            "List one-to-one, group, and meeting chats",
            vec![
                described(
                    field("id", "string"),
                    "Chat ID for messages list/send; the chat with yourself is 48:notes on desktop",
                ),
                json!({"name": "chatType", "type": "string", "enum": ["oneOnOne", "group", "meeting"]}),
                nullable_field("topic", "string"),
                described(field("lastUpdatedDateTime", "string"), "RFC 3339"),
                json!({"name": "members", "type": "array", "items": {"type": "object", "fields": [
                    field("userId", "string"),
                    nullable_field("displayName", "string"),
                    described(field("avatarData", "string"), "Optional desktop-only raster data URI, from a photo already loaded by the selected Teams page; absent when unavailable")
                ]}}),
                described(
                    field("avatarData", "string"),
                    "Optional desktop-only one-to-one chat avatar as a raster data URI; member photos may be available for groups",
                ),
                object_field(
                    "viewpoint",
                    true,
                    "The signed-in user's read state",
                    vec![nullable_field("lastMessageReadDateTime", "string")],
                ),
                object_field(
                    "lastMessagePreview",
                    true,
                    "Latest message; desktop only",
                    vec![
                        field("id", "string"),
                        field("createdDateTime", "string"),
                        sender(),
                        body(),
                    ],
                ),
            ],
        ),
        {
            let mut value = paged(
                "messages list",
                "List messages from one chat, or from a channel with optional admin-consented access",
                vec![
                    field("id", "string"),
                    described(
                        field("createdDateTime", "string"),
                        "RFC 3339; pages are newest first",
                    ),
                    sender(),
                    body(),
                    described(nullable_field("deleted", "boolean"), "Desktop only"),
                    described(
                        nullable_field("clientMessageId", "string"),
                        "Desktop cache only; exact send correlation ID",
                    ),
                    described(
                        nullable_field("quotedMessageId", "string"),
                        "Desktop cache only; earlier message quoted by this message",
                    ),
                    described(
                        nullable_field("status", "string"),
                        "Desktop cache only; raw Teams status",
                    ),
                ],
            );
            let args = value["args"].as_array_mut().unwrap();
            args.splice(0..0, conversation_args());
            value
        },
        {
            let mut value = offset_paged(
                "messages search",
                "Search chat messages globally by literal plain text; channels and people are excluded; desktop results cover only the synchronized local cache",
                vec![
                    field("id", "string"),
                    described(
                        field("chatId", "string"),
                        "Containing chat ID; use it to open the conversation",
                    ),
                    described(nullable_field("createdDateTime", "string"), "RFC 3339"),
                    nullable_field("sender", "string"),
                    described(
                        nullable_field("snippet", "string"),
                        "Sanitized search summary, not necessarily the full message body",
                    ),
                    object_field(
                        "chat",
                        true,
                        "Chat metadata when already available; desktop results always carry it",
                        vec![
                            field("id", "string"),
                            nullable_field("topic", "string"),
                            field("chatType", "string"),
                        ],
                    ),
                ],
            );
            let args = value["args"].as_array_mut().unwrap();
            args[0] = json!({"name":"--limit","type":"integer","default":25,"x-minimum":1,"x-maximum":25,"description":"Maximum results in this page; Graph accepts at most 25"});
            args[1]["x-maximum"] = json!(crate::graph::MAX_MESSAGE_SEARCH_OFFSET);
            args.insert(
                0,
                required_arg(
                    "query",
                    "string",
                    "Literal plain text to find; Graph KQL operators are escaped",
                ),
            );
            value["envelope_fields"] = json!({
                "partial": {"reason": "Present as desktop_scan_limit when a bounded cache scan stopped early; partial pages have no next_offset"}
            });
            value
        },
        {
            let mut value = paged(
                "messages recordings",
                "List meeting recordings and transcript links found in one chat's messages, newest first; reads one page of messages unless --pages asks for more",
                vec![
                    field("message_id", "string"),
                    nullable_field("created", "string"),
                    nullable_field("title", "string"),
                    described(
                        nullable_field("duration_seconds", "integer"),
                        "Length of the recording in whole seconds",
                    ),
                    described(
                        nullable_field("recording_url", "string"),
                        "OneDrive sharing link of the recording",
                    ),
                    described(
                        nullable_field("transcript_url", "string"),
                        "Transcript content URL. Download it with `sharepoint files download <url> --path -`; add `--format json` for speaker names, which the default WebVTT lacks. Always null on a Graph profile",
                    ),
                    described(
                        nullable_field("transcript_id", "string"),
                        "Always null on a Graph profile",
                    ),
                ],
            );
            let args = value["args"].as_array_mut().unwrap();
            args[0]["description"] = json!("Maximum messages read per page");
            args.splice(
                0..0,
                [
                    json!({"name": "--chat", "type": "string", "required": true, "description": "Chat ID from chats list"}),
                    json!({"name": "--pages", "type": "integer", "default": 1, "x-minimum": 1, "x-maximum": crate::recording::MAX_PAGES, "description": "Pages of messages to read in this call, going back from the newest or from --cursor; next_cursor continues after the last page read"}),
                    json!({"name": "--stop-after", "type": "integer", "x-minimum": 1, "description": "Stop reading further pages once this many recordings are found; a page is always listed whole, so more can be returned"}),
                ],
            );
            value["envelope_fields"] = json!({
                "pages_read": "Pages of messages read in this call",
                "interrupted": "Present only when a page after the first failed with rate_limit, api_error or unexpected_error: {kind, message, retryable} of the error envelope, plus retry_after_seconds when Microsoft sends it. items holds the pages read before it, next_cursor resumes at the failed page, and the exit code is 0. A failure of the first page, or any other kind of failure, is an error instead",
                "skipped": {
                    "without_link": "Recording messages with no link: the recording is still being processed, or it failed",
                    "unreadable": "Recording messages that hold a URL but no link where this version reads one; a recording may be missing from items"
                }
            });
            value
        },
        {
            let mut value = single(
                "messages send",
                "Send one plain-text message, or quote an earlier chat message with --reply-to",
                "non_idempotent",
                vec![
                    described(field("id", "string"), "Message ID"),
                    nullable_field("createdDateTime", "string"),
                    nullable_field("webUrl", "string"),
                    nullable_field("chatId", "string"),
                    described(
                        nullable_field("source", "string"),
                        "\"desktop\" for desktop sends",
                    ),
                    described(
                        nullable_field("clientMessageId", "string"),
                        "Desktop only; correlation ID, not an idempotency key",
                    ),
                    described(
                        nullable_field("quotedMessageId", "string"),
                        "Desktop only; target of a confirmed quoted reply",
                    ),
                    described(
                        nullable_field("delivery_state", "string"),
                        "Desktop only: submitted, queued, delivered, failed or unknown",
                    ),
                    described(
                        nullable_field("status", "string"),
                        "Desktop only; Teams' own delivery label, e.g. Delivered",
                    ),
                ],
            );
            let mut args = conversation_args();
            args.push(json!({"name": "--body", "type": "string", "required": true, "x-max-length": crate::desktop::MAX_BODY,
                "description": "Plain-text message body, or - to read it from stdin; must not be blank"}));
            args.push(json!({"name":"--reply-to","type":"string","x-requires":["--chat"],"x-conflicts":["--team","--channel"],
                "description":"Quote an earlier message in this chat; Graph uses replyWithQuote, cache-backed desktop uses Teams' native quoted send; unsupported on rendered-row browser profiles"}));
            value["args"] = json!(args);
            value["confirmation_bypass_arg"] = json!("--yes");
            value
        },
        json!({"name":"tui", "description":"Open the keyboard-first terminal interface; reopens an opted-in browser session on an interactive terminal; offers a confirmed Teams debugging restart on WSL when no endpoint listens; Enter sends a chat message or selected quoted reply on a profile that allows writes", "effects":"non_idempotent", "output_kind":"opaque", "media_type":"text/plain", "requires_tty":true, "args":[arg("--demo", "boolean", "Use deterministic sample data"), arg("--snapshot", "boolean", "Print one ANSI-free demo frame")]}),
        {
            let mut value = single(
                "doctor",
                "Check configuration and the selected backend's access (desktop checks endpoint metadata)",
                "read_only",
                vec![
                    field("backend", "string"),
                    array_field("checks", "object"),
                    field("healthy", "boolean"),
                    nullable_field("connection", "object"),
                    nullable_field("endpoint_available", "boolean"),
                    field("session_verified", "boolean"),
                    debugging_setup(),
                ],
            );
            value["args"] = json!([arg(
                "--offline",
                "boolean",
                "Check local state without contacting Graph or the desktop endpoint"
            )]);
            value
        },
        single(
            "capabilities",
            "Describe supported and deliberately unsupported capabilities",
            "read_only",
            vec![
                array_field("supported", "string"),
                array_field("unsupported", "string"),
                array_field("account_types", "string"),
                field("api", "string"),
                array_field("notes", "string"),
                field("backends", "object"),
            ],
        ),
        json!({
            "name":"schema",
            "description":"Emit the offline CLI Spec v0.3 contract",
            "effects":"read_only",
            "cardinality":"single",
            "stdout_schema":{},
            "args":[arg("--command", "string", "Return only one complete command path")]
        }),
        json!({"name":"completions", "description":"Generate a shell completion script", "effects":"read_only", "output_kind":"opaque", "media_type":"text/plain", "args":[arg("shell", "string", "Shell name")]}),
    ];
    let mut status = single(
        "messages status",
        "Reconcile one client message ID against the newest 50 cached desktop messages; absence remains unknown",
        "read_only",
        vec![
            field("chatId", "string"),
            field("clientMessageId", "string"),
            field("found", "boolean"),
            nullable_field("id", "string"),
            nullable_field("status", "string"),
            described(
                nullable_field("quotedMessageId", "string"),
                "Quote target found with the original client ID, when present",
            ),
            described(
                nullable_field("quote_matches", "boolean"),
                "Whether the cached quote target matches the intended reply; only quoted delivery checks",
            ),
            field("delivery_state", "string"),
            field("source", "string"),
            field("scope", "string"),
            field("retryable", "boolean"),
        ],
    );
    status["args"] = json!([
        required_arg("--chat", "string", "Chat ID"),
        required_arg(
            "--client-message-id",
            "string",
            "18-digit correlation ID returned by send or unconfirmed error"
        )
    ]);
    commands.push(status);
    for (name, description, effects) in [
        (
            "desktop login",
            "Sign in visibly, verify chats, then restart headless with the same dedicated profile; browser only, requires confirmation",
            "non_idempotent",
        ),
        (
            "desktop status",
            "Inspect endpoint metadata and managed-session state; does not verify sign-in",
            "read_only",
        ),
        (
            "desktop connect",
            "Open a dedicated browser, or restart native Teams with debugging; requires confirmation",
            "non_idempotent",
        ),
        (
            "desktop disconnect",
            "Close the verified dedicated browser, or restart managed native Teams normally; requires confirmation",
            "non_idempotent",
        ),
        (
            "desktop recover",
            "Restore interrupted native settings; browser recovery may close a verified dedicated browser and requires confirmation",
            "idempotent",
        ),
    ] {
        let mut value = single(
            name,
            description,
            effects,
            vec![
                field("port", "integer"),
                nullable_field("endpoint_available", "boolean"),
                field("session_verified", "boolean"),
                field("management", "object"),
                nullable_field("connection", "object"),
                nullable_field("browser_profile", "string"),
            ],
        );
        value["args"] = json!([{"name":"--desktop-client","type":"string","enum":["native","browser","browser-core","on-demand","dedicated"],"description":"Override the configured desktop client"},{"name":"--port","type":"integer","x-minimum":1024,"x-maximum":65535,"description":"Override selected profile port"}]);
        if name == "desktop connect" {
            value["args"].as_array_mut().expect("args").push(arg(
                "--visible",
                "boolean",
                "Open the browser visibly for sign-in; browser client only",
            ));
        }
        if matches!(
            name,
            "desktop login" | "desktop connect" | "desktop disconnect" | "desktop recover"
        ) {
            value["confirmation_bypass_arg"] = json!("--yes");
        }
        commands.push(value);
    }
    let mut supervise = single(
        "desktop supervise",
        "Application browser lifetime protocol: emits a client token, then closes only application-owned browsers when stdin closes and their last user exits; macOS/Linux only",
        "idempotent",
        vec![field("protocol", "integer"), field("client", "string")],
    );
    supervise["args"] = json!([arg(
        "--keep-alive",
        "boolean",
        "Preserve newly started browsers after the application exits"
    )]);
    commands.push(supervise);
    let mut port = single(
        "desktop chat-port",
        "Listen on the selected on-demand profile’s authenticated IPv4 loopback port until stdin closes. Browsers open only for accepted chat requests.",
        "non_idempotent",
        vec![
            field("listening", "boolean"),
            field("port", "integer"),
            field("transport", "string"),
            field("allow_replies", "boolean"),
        ],
    );
    port["confirmation_bypass_arg"] = json!("--yes");
    port["args"] = json!([arg(
        "--allow-replies",
        "boolean",
        "Permit explicitly requested replies on a writable profile"
    )]);
    commands.push(port);
    if crate::desktop::MANAGED_PREVIEW {
        commands.retain(|cmd| {
            !matches!(
                cmd["name"].as_str(),
                Some(
                    "desktop supervise"
                        | "desktop connect"
                        | "desktop disconnect"
                        | "desktop recover"
                        | "desktop clear-flags"
                        | "desktop status"
                )
            )
        });
    }

    for (name, surface) in [
        ("desktop personal-session", "personal"),
        ("desktop work-session", "work or school"),
    ] {
        commands.push(json!({
        "name":name,
        "description":format!("Start the official {surface} Teams web app in a dedicated browser. Teams may reopen the last chat and mark it read. Reads rendered chats for one JSON-lines caller until stdin closes."),
        "effects":"non_idempotent", "output_kind":"opaque", "media_type":"application/x-ndjson",
        "confirmation_bypass_arg":"--yes", "args":[arg("--visible","boolean","Show the dedicated browser for sign-in"),arg("--on-demand","boolean","Require an on-demand profile. Close after one list, history or send."),arg("--expected-port","integer","Require this saved profile storage port before opening the browser")],
        "requires_tty":false
    }));
    }
    for command in &mut commands {
        let name = command["name"].as_str().unwrap_or_default().to_string();
        let mut errors = vec!["invalid_input", "unexpected_error"];
        errors.extend(command_errors(&name));
        command["errors"] = json!(errors);
        let example = example(&name);
        if !example.is_null() {
            command["example"] = example;
        }
        command["extensions"] = json!({"backends": match command["name"].as_str().unwrap_or_default() {
            "auth login" | "auth logout" | "whoami" | "list" | "channels list" => vec!["graph"],
            "desktop chat-port" | "desktop status" | "desktop login" | "desktop connect" | "desktop disconnect" | "desktop recover" | "desktop supervise" | "desktop personal-session" | "desktop work-session" | "messages status" => vec!["desktop"],
            _ => vec!["graph", "desktop"],
        }});
        match command["name"].as_str().unwrap_or_default() {
            "desktop personal-session" | "desktop work-session" => {
                command["extensions"]["protocol"] = json!({"version":1,"transport":"stdio","on_demand":true,"requests":["chats","open","history","send","close"],"send":"One submission to the selected chat. Requires a writable profile. reply_to is explicitly unsupported and never falls through to plain send. Never retry an unknown outcome.","history":"Only the explicitly opened chat can be read. Both lists contain only rows presently rendered in Teams."});
            }
            "desktop chat-port" => {
                command["extensions"]["protocol"] = json!({"version":1,"transport":"tls_loopback","profile":"on_demand","clients":"Use --yes --via-chat-port with chats list, messages list or messages send.","replies":"Requires --allow-replies and a writable profile.","lifetime":"stdin EOF stops the listener."});
            }
            "desktop supervise" => {
                command["extensions"]["stdin_lifetime"] = json!(true);
            }
            "tui" | "chats list" | "messages list" | "messages send"
                if crate::desktop::MANAGED_PREVIEW =>
            {
                command["extensions"]["desktop"] = json!(
                    "Uses the selected, separately signed-in browser on macOS or Linux (including WSL). Reads rendered chats and messages. Sending requires a writable profile."
                );
            }
            "tui" => {
                command["extensions"]["desktop"] = json!(
                    "macOS/Windows/WSL (browser client also on Linux); chats and chat messages from the Teams client's local cache; sending needs a profile created with --allow-send"
                )
            }
            "messages search" if crate::desktop::MANAGED_PREVIEW => {
                command["extensions"]["desktop"] = json!(
                    "Unsupported: on-demand and dedicated profiles expose only rendered rows, not searchable history"
                );
            }
            "messages search" => {
                command["extensions"]["graph"] = json!(
                    "Microsoft Search chatMessage queries using Chat.Read; literal text is quoted and KQL-looking input is escaped; channels are excluded; pages contain at most 25 raw hits"
                );
                command["extensions"]["desktop"] = json!(
                    "Native and full-browser cache-backed profiles search the selected account's bounded local cache; partial scans have no continuation; on-demand/dedicated rendered-row profiles are unsupported"
                );
            }
            "messages recordings" if crate::desktop::MANAGED_PREVIEW => {
                command["extensions"]["desktop"] = json!(
                    "Unsupported: the browser reads rendered rows, which carry no recording links"
                );
            }
            "messages recordings" => {
                command["extensions"]["graph"] = json!(
                    "Reads each recording's link from the message's eventDetail; Graph does not expose the transcript, so transcript_url and transcript_id are null"
                );
                command["extensions"]["desktop"] = json!(
                    "macOS/Windows/WSL (browser client also on Linux); read from the Teams client's local cache, which holds the recording and transcript links; pages carry source \"desktop_cache\"; a dedicated browser profile reads rendered rows without these links and returns unsupported"
                )
            }
            "chats list" | "messages list" => {
                command["extensions"]["desktop"] = json!(
                    "macOS/Windows/WSL (browser client also on Linux); chats, not channels; read from the Teams client's local cache; pages carry source \"desktop_cache\""
                )
            }
            "messages send" => {
                command["extensions"]["desktop"] = json!(
                    "macOS/Windows/WSL (browser client also on Linux); plain-text chat messages and native quoted replies through the running Teams window; needs a profile created with `init --allow-send`; prompts on a terminal and needs --yes otherwise; results carry source \"desktop\", clientMessageId, quote identity when present and Teams' status; on-demand/dedicated rendered-row profiles do not support --reply-to"
                )
            }
            "people search" => {
                command["extensions"]["graph"] = json!(
                    "Work/school directory profiles; User.ReadBasic.All consent required; guest callers and personal accounts unsupported"
                );
                command["extensions"]["desktop"] = json!(
                    "Uses the selected Teams client's own people search; IDs belong to that account and must not be reused with another profile"
                );
            }
            "chats create" => {
                command["extensions"]["graph"] = json!(
                    "Chat.Create; includes the signed-in user and verified recipient; returns an existing one-on-one chat when present; no automatic retry after an unconfirmed response"
                );
                command["extensions"]["desktop"] = json!(
                    "Needs a profile created with --allow-send; opens or creates a one-to-one chat through the selected Teams client; requires --yes without a terminal; sends no message"
                );
            }
            _ => {}
        }
    }
    if let Some(filter) = command_filter {
        commands.retain(|value| value["name"] == filter);
    }
    json!({
        "$schema": "https://clispec.dev/schema/v0.3.json",
        "clispec": "0.3",
        "name": "teams",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "A Microsoft Teams CLI and TUI designed equally for humans and agents",
        "output": {"tty": "text", "piped": "json"},
        "global_args": [arg("--via-chat-port","boolean","Use the local authenticated on-demand service for a confirmed chat request"),
            {"name":"--output", "short":"-o", "type":"string", "enum":["auto","text","json"], "default":"auto", "description":"Output format"},
            {"name":"--profile", "type":"string", "x-env":"TEAMS_PROFILE", "description":"Configuration profile; defaults to the active one"},
            {"name":"--quiet", "type":"boolean", "description":"Suppress informational stderr output"},
            {"name":"--yes", "short":"-y", "type":"boolean", "description":"Confirm without prompting (conversation creation, desktop sends, profile removal)"}
        ],
        "commands": commands,
        "errors": error::ALL.iter().map(|e| json!({"kind":e.kind,"exit_code":e.exit_code,"retryable":e.retryable,"description":e.description})).collect::<Vec<_>>(),
        "extensions": {
            "backends":backend_capabilities(),
            "authentication":"delegated_oauth",
            "api":"Microsoft Graph v1.0",
            "default_client_id": crate::config::DEFAULT_CLIENT_ID,
            "login_modes":["browser_pkce","device_code"],
            "read_only_env":"TEAMS_READ_ONLY",
            "environment":{
                "TEAMS_PROFILE":"Profile to use when --profile is not given",
                "TEAMS_READ_ONLY":"true blocks every remote write; false cannot unlock a desktop profile",
                "TEAMS_ACCESS_TOKEN":"Graph access token that overrides the stored credential for this run",
                "TEAMS_CLIENT_ID":"Graph application ID override",
                "TEAMS_TENANT":"Graph tenant override",
                "TEAMS_DESKTOP_HELPER":"Path to a teams.exe speaking the same helper protocol to use as the WSL desktop helper"
            },
            "collection_envelope":{
                "items":"array of records described by the command's output_fields",
                "next_cursor":"cursor-paged commands: pass to --cursor for the next page; absent on the last page",
                "next_offset":"offset-paged commands: pass to --offset for the next page; absent on the last page",
                "truncated":"true when more records exist",
                "partial":"messages search only: {reason: desktop_scan_limit} when a bounded desktop scan stopped early; no next_offset is returned",
                "source":if crate::desktop::MANAGED_PREVIEW { "rendered_ui for dedicated browser chats; absent for Graph" } else { "desktop_cache for cache-backed profiles, rendered_ui for dedicated browser chats; absent for Graph" }
            },
            "error_envelope":"stderr carries {\"error\":{\"kind\",\"message\",\"retryable\"}} when stdout is not a terminal or --output json is given; rate_limit adds retry_after_seconds when Microsoft sends it; uncertain desktop sends add chatId, clientMessageId and delivery_state unknown",
            "idempotency":"Sends cannot be made idempotent: neither Graph nor Teams accepts a caller-supplied key. Never resend after unconfirmed without reading the conversation first.",
            "baseline_scopes": crate::auth::BASE_SCOPES.split_whitespace().collect::<Vec<_>>(),
            "privileged_scopes":[crate::auth::CHANNEL_HISTORY_SCOPE]
        }
    })
}

pub fn backend_capabilities() -> Value {
    let mut capabilities = json!({
        "graph":{"default":true,"authentication":"delegated_oauth","api":"Microsoft Graph v1.0","account_types":["Microsoft 365 work or school"]},
        "desktop":{"experimental":true,"read_only_by_default":true,"platforms":["macos","windows","wsl","linux"],"clients":{"native":["macos","windows","wsl"],"browser":["macos","linux","wsl"],"browser-core":["macos","linux","wsl"],"on-demand":["macos","linux","wsl"],"dedicated":["macos","linux","wsl"]},"dedicated":{"account_types":["personal","work-school"],"sessions":{"personal":"desktop personal-session","work-school":"desktop work-session"},"transport":"private_pipe","history":"rendered_rows","pagination":false},"on_demand":{"account_types":["personal","work-school"],"transport":"private_pipe","background_updates":false,"browser_core_alias":true},
            "account_types":["Microsoft 365 work or school","personal Microsoft accounts"],"account_selection":"account_type_then_single_account_only",
            "authentication":"teams_desktop_session_unverified","supported":["configuration","connection metadata","doctor","auth status","managed connect/status/disconnect/recover","delivery reconciliation by client message ID","people search","create or reuse one-to-one chats (opt-in)","chats (macos, windows, wsl; browser also on linux)","chat messages (macos, windows, wsl; browser also on linux)","global chat-message search (bounded synchronized cache; native and full-browser clients)","send plain-text chat messages and native quoted replies (macos, windows, wsl; browser also on linux; opt-in)","TUI (macos, windows, wsl; browser also on linux)"],
            "unsupported":["teams and channels","identity","channel messages and channel replies, mentions, attachments and edits","quoted replies on on-demand/dedicated rendered-row profiles","subscriptions","unconfirmed Teams launch or restart"],
            "requires":"native: Teams-owned loopback debugging endpoint (WSL needs Windows interop); browser: installed Chrome/Chromium/Edge with a dedicated profile and visible initial sign-in",
            "transport":{"macos":"native_loopback","windows":"windows_native","wsl":"windows_helper_stdio","browser":"dedicated_chromium_loopback"},
            "chat_source":"desktop_cache","session_verified":false,"default_port":crate::config::DEFAULT_DESKTOP_PORT}
    });
    capabilities["desktop"]["on_demand"]["optional_transport"] =
        json!("authenticated_tls_loopback");
    if crate::desktop::MANAGED_PREVIEW {
        capabilities["desktop"] = json!({"experimental":true,"read_only_by_default":true,"platforms":["macos","linux","wsl"],"clients":{"on-demand":["macos","linux","wsl"],"dedicated":["macos","linux","wsl"]},"account_types":["personal","work_school"],"chat_source":"rendered_ui","transports":["private_pipe","authenticated_tls_loopback"],"shared_sessions":false});
    }
    capabilities
}
