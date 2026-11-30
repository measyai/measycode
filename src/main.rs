//! MeasyCode — an AI coding agent that lives in your terminal.

mod agent;
mod api;
mod auth;
mod config;
mod image;
mod jsonl;
mod mcp;
mod print;
mod prompt;
mod session;
mod term;
mod tools;
mod update;
mod web;
mod workspace;

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

use agent::{Agent, Effort, Event, Mode, Sink};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_MODEL: &str = "measyai/cipher";

const HELP: &str = "MeasyCode — an AI coding agent that lives in your terminal

Usage:
  measy [options] [message]       start in the current folder
  measy -p \"task\" [options]       run one task without the interface
  measy login | logout | whoami   account
  measy update                    install the latest version

Options:
  -m, --model <id>        model to use (default measyai/cipher, remembered by /model)
      --mode <mode>       safe | balanced | edits | developer | plan
      --auto              Developer mode: never ask
  -e, --effort <level>    low | medium | high | ultracode
  -c, --continue          continue the last conversation in this folder
  -r, --resume [id]       pick (or name) a conversation to continue
  -d, --dir <path>        work in another folder
  -p, --print <task>      non-interactive; reads stdin as well when piped
      --output <format>   text | json | stream-json (with -p)
  -i, --image <file>      attach an image (with -p; repeatable)
      --verbose           show tool progress on stderr (with -p)
      --no-think          hide the model's reasoning
      --jsonl             JSON-lines protocol on stdio (editors, apps)
  -v, --version
  -h, --help

Environment: MEASYAI_API_KEY, MEASYAI_API_URL, NO_COLOR.
Docs: https://docs.measyai.com";

#[derive(Default)]
struct Args {
    model: Option<String>,
    mode: Option<String>,
    effort: Option<String>,
    dir: Option<String>,
    env: Option<String>,
    print: Option<String>,
    output: Option<String>,
    verbose: bool,
    jsonl: bool,
    think: Option<bool>,
    resume: Option<Option<String>>,
    command: Option<String>,
    message: Vec<String>,
    images: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args::default();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let mut rest_is_message = false;
    while i < raw.len() {
        let arg = raw[i].clone();
        i += 1;
        if rest_is_message || !arg.starts_with('-') || arg == "-" {
            if a.message.is_empty() && a.command.is_none() && matches!(arg.as_str(), "login" | "logout" | "whoami" | "update" | "version" | "help") {
                a.command = Some(arg);
            } else {
                a.message.push(arg);
            }
            continue;
        }
        if arg == "--" {
            rest_is_message = true;
            continue;
        }
        // Go-style single dash and GNU double dash both work; so does -x=value.
        let flag = arg.trim_start_matches('-');
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (flag.to_string(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            let v = raw.get(i).cloned().ok_or_else(|| format!("{what} needs a value"))?;
            i += 1;
            Ok(v)
        };
        match name.as_str() {
            "m" | "model" => a.model = Some(value("--model")?),
            "mode" | "approval" | "permission-mode" => a.mode = Some(value("--mode")?),
            "auto" | "yolo" | "dangerously-skip-permissions" => a.mode = Some("developer".into()),
            "e" | "effort" => a.effort = Some(value("--effort")?),
            "d" | "dir" | "C" => a.dir = Some(value("--dir")?),
            "env" => a.env = Some(value("--env")?),
            "p" | "print" => {
                // -p may stand alone (prompt from the remaining words or stdin).
                let next = inline.clone().or_else(|| raw.get(i).filter(|v| !v.starts_with('-')).cloned());
                if next.is_some() && inline.is_none() {
                    i += 1;
                }
                a.print = Some(next.unwrap_or_default());
            }
            "output" | "output-format" | "o" => a.output = Some(value("--output")?),
            "i" | "image" => a.images.push(value("--image")?),
            "verbose" => a.verbose = true,
            "jsonl" => a.jsonl = true,
            "think" => a.think = Some(inline.as_deref().map(|v| v != "false" && v != "0").unwrap_or(true)),
            "no-think" => a.think = Some(false),
            "c" | "continue" => a.resume = Some(None),
            "r" | "resume" => {
                let id = inline.clone().or_else(|| raw.get(i).filter(|v| !v.starts_with('-') && v.len() >= 6 && !v.contains(' ')).cloned());
                if id.is_some() && inline.is_none() {
                    i += 1;
                }
                a.resume = Some(Some(id.unwrap_or_default()));
            }
            "login" | "logout" | "whoami" | "update" => a.command = Some(name.clone()),
            "v" | "version" => a.command = Some("version".into()),
            "h" | "help" => a.command = Some("help".into()),
            other => return Err(format!("unknown option -{other} (measy --help)")),
        }
    }
    Ok(a)
}

/// One-shot commands print plain lines.
struct Plain;
impl Sink for Plain {
    fn send(&self, _: Event) {}
}

fn die(msg: &str) -> ! {
    eprintln!("measy: {msg}");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args = parse_args().unwrap_or_else(|e| die(&e));
    if std::env::var_os("NO_COLOR").is_some() || !std::io::stdout().is_terminal() && std::env::var_os("FORCE_COLOR").is_none() {
        term::style::set_color(false);
    }
    #[cfg(windows)]
    {
        // Older consoles need VT processing switched on for colours.
        let _ = crossterm::ansi_support::supports_ansi();
    }

    match args.command.as_deref() {
        Some("help") => {
            println!("{HELP}");
            return;
        }
        Some("version") => {
            println!("measy {VERSION}");
            return;
        }
        Some("update") => match update::update(false).await {
            Ok(m) => return println!("{m}"),
            Err(e) => die(&e),
        },
        Some("logout") => {
            match auth::clear() {
                Ok(()) => println!("Signed out on this machine (change your password at measyai.com to end every session)."),
                Err(e) => die(&e),
            }
            return;
        }
        _ => {}
    }

    let cwd = workspace::enter(args.dir.as_deref().unwrap_or(".")).unwrap_or_else(|e| die(&e));
    config::load_env(&cwd.join(args.env.as_deref().unwrap_or(".env")));
    let settings = config::Settings::load();

    match args.command.as_deref() {
        Some("login") => {
            let r = auth::browser_login(|s| {
                println!("\nOpen {}\nand enter {}\n\n(the browser should open on its own · Ctrl-C to cancel)", s.verification_uri, s.user_code);
            })
            .await;
            match r {
                Ok(c) => return println!("Signed in as {} · Browser Session\nSaved to {}", c.label(), auth::path().display()),
                Err(e) => die(&e),
            }
        }
        Some("whoami") => {
            let Some(c) = auth::resolve() else { die("not signed in — run `measy login`") };
            match auth::identity(&c, Duration::from_secs(15)).await {
                Ok(id) => {
                    println!("{} {}", id.user.email, if id.user.display_name.is_empty() { String::new() } else { format!("({})", id.user.display_name) });
                    println!("plan  {}", auth::plan_label(&id.plan));
                    println!("auth  {}", auth::auth_method_label(&id.auth_method));
                    return;
                }
                Err(e) => die(&e.message),
            }
        }
        _ => {}
    }

    let model = args.model.clone().or(settings.model.clone()).unwrap_or_else(|| DEFAULT_MODEL.into());
    let mode = args
        .mode
        .as_deref()
        .or(settings.approval.as_deref())
        .map(|m| Mode::parse(m).unwrap_or_else(|| die(&format!("unknown mode {m}"))))
        .unwrap_or(Mode::Balanced);
    let effort = args
        .effort
        .as_deref()
        .or(settings.effort.as_deref())
        .map(|e| Effort::parse(e).unwrap_or_else(|| die(&format!("unknown effort {e}"))))
        .unwrap_or(Effort::Medium);
    let show_thinking = args.think.or(settings.show_thinking).unwrap_or(true);

    let mcp = Arc::new(mcp::Registry::load(&cwd).await);
    let mut agent = Agent::new(auth::resolve(), model, cwd.clone(), mode, effort, mcp, Arc::new(Plain));

    if args.jsonl {
        jsonl::run(agent, show_thinking).await;
        return;
    }

    let stdin_piped = !std::io::stdin().is_terminal();
    if args.print.is_some() || stdin_piped || !std::io::stdout().is_terminal() {
        let mut prompt = args.print.clone().unwrap_or_default();
        if !args.message.is_empty() {
            prompt = format!("{prompt} {}", args.message.join(" ")).trim().to_string();
        }
        if stdin_piped {
            let mut input = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
            if !input.trim().is_empty() {
                prompt = if prompt.is_empty() { input } else { format!("{prompt}\n\n<stdin>\n{input}\n</stdin>") };
            }
        }
        if prompt.trim().is_empty() {
            die("nothing to do: give a task with -p \"…\" or pipe one in");
        }
        if agent.creds.is_none() {
            die("not signed in — run `measy login` or set MEASYAI_API_KEY");
        }
        if let Some(r) = &args.resume {
            let s = match r {
                Some(id) if !id.is_empty() => session::Session::load(&cwd, id),
                _ => session::Session::latest(&cwd),
            };
            if let Some(s) = s {
                agent.resume(s);
            }
        }
        let (prompt, mut images, problems) = term::editor::attach_mentions(&prompt, &cwd);
        for p in problems {
            eprintln!("measy: not attached: {p}");
        }
        for path in &args.images {
            match image::from_path(&workspace::expand(path).unwrap_or_else(|e| die(&e))) {
                Ok(img) => images.push(img),
                Err(e) => die(&e),
            }
        }
        if images.len() > image::MAX_PER_MESSAGE {
            die(&format!("at most {} images per message", image::MAX_PER_MESSAGE));
        }
        let output = args.output.as_deref().map(|o| print::Output::parse(o).unwrap_or_else(|| die(&format!("unknown output {o}")))).unwrap_or(print::Output::Text);
        let code = print::run(agent, prompt, images, output, args.verbose).await;
        std::process::exit(code);
    }

    let resume = args.resume.clone().map(|r| r.filter(|id| !id.is_empty()));
    // `-r` without an id opens the picker once the session is up.
    let pick = matches!(&args.resume, Some(Some(id)) if id.is_empty());
    let initial = (!args.message.is_empty()).then(|| args.message.join(" "));
    let opts = term::Options { resume: if pick { None } else { resume }, initial: if pick { Some("/resume".into()) } else { initial } };
    term::run(agent, settings, show_thinking, opts).await;
}
