//! 极简命令行参数解析（argparse 风格）：保持 `fai` / `fai-agent` 等入口的选项名、默认值、choices、
//! 互斥组与错误退出码（参数错误 exit 2，-h/--help exit 0）完全一致。

use indexmap::IndexMap;

#[derive(Clone, Debug)]
pub enum Kind {
    Flag,
    Value { metavar: String, int: bool, choices: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct Opt {
    pub long: String,
    pub short: Option<String>,
    pub dest: String,
    pub kind: Kind,
    pub default: Option<String>,
    pub help: String,
    pub group: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Parser {
    pub prog: String,
    pub description: String,
    pub opts: Vec<Opt>,
    pub subs: IndexMap<String, (String, Parser)>,
    pub sub_required: bool,
    groups: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Args {
    pub cmd: Option<String>,
    pub values: IndexMap<String, String>,
    pub flags: IndexMap<String, bool>,
}

impl Args {
    pub fn get(&self, dest: &str) -> Option<&str> {
        self.values.get(dest).map(|s| s.as_str())
    }
    pub fn flag(&self, dest: &str) -> bool {
        self.flags.get(dest).copied().unwrap_or(false)
    }
    pub fn int(&self, dest: &str) -> Option<i64> {
        self.get(dest).and_then(|s| s.parse().ok())
    }
}

pub enum Outcome {
    Ok(Args),
    Exit(i32),
}

fn dest_of(long: &str) -> String {
    long.trim_start_matches('-').replace('-', "_")
}

impl Parser {
    pub fn new(prog: &str, description: &str) -> Self {
        Parser { prog: prog.into(), description: description.into(), ..Default::default() }
    }

    pub fn flag(&mut self, long: &str, short: Option<&str>, help: &str) -> &mut Self {
        self.opts.push(Opt {
            long: long.into(),
            short: short.map(|s| s.into()),
            dest: dest_of(long),
            kind: Kind::Flag,
            default: None,
            help: help.into(),
            group: None,
        });
        self
    }

    pub fn value(&mut self, long: &str, help: &str) -> &mut Self {
        self.value_full(long, None, help, None, false, &[], None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn value_full(
        &mut self,
        long: &str,
        short: Option<&str>,
        help: &str,
        default: Option<&str>,
        int: bool,
        choices: &[&str],
        metavar: Option<&str>,
    ) -> &mut Self {
        let dest = dest_of(long);
        self.opts.push(Opt {
            long: long.into(),
            short: short.map(|s| s.into()),
            dest: dest.clone(),
            kind: Kind::Value {
                metavar: metavar.map(|s| s.to_string()).unwrap_or_else(|| dest.to_uppercase()),
                int,
                choices: choices.iter().map(|s| s.to_string()).collect(),
            },
            default: default.map(|s| s.into()),
            help: help.into(),
            group: None,
        });
        self
    }

    /// 把最近加入的 n 个选项放进同一个互斥组。
    pub fn mutex_last(&mut self, n: usize) -> &mut Self {
        self.groups += 1;
        let g = self.groups;
        let len = self.opts.len();
        for o in &mut self.opts[len - n..] {
            o.group = Some(g);
        }
        self
    }

    pub fn sub(&mut self, name: &str, help: &str, p: Parser) -> &mut Self {
        self.subs.insert(name.into(), (help.into(), p));
        self.sub_required = true;
        self
    }

    fn opt_usage(o: &Opt) -> String {
        let flag = o.short.clone().unwrap_or_else(|| o.long.clone());
        match &o.kind {
            Kind::Flag => format!("[{}]", flag),
            Kind::Value { metavar, choices, .. } => {
                let mv = if choices.is_empty() { metavar.clone() } else { format!("{{{}}}", choices.join(",")) };
                format!("[{} {}]", flag, mv)
            }
        }
    }

    pub fn usage(&self) -> String {
        let mut parts = vec![format!("usage: {} [-h]", self.prog)];
        for o in &self.opts {
            parts.push(Self::opt_usage(o));
        }
        if !self.subs.is_empty() {
            parts.push(format!("{{{}}} ...", self.subs.keys().cloned().collect::<Vec<_>>().join(",")));
        }
        parts.join(" ")
    }

    pub fn help(&self) -> String {
        let mut s = self.usage();
        s.push_str("\n\n");
        if !self.description.is_empty() {
            s.push_str(&self.description);
            s.push_str("\n\n");
        }
        if !self.subs.is_empty() {
            s.push_str("positional arguments:\n");
            s.push_str(&format!("  {{{}}}\n", self.subs.keys().cloned().collect::<Vec<_>>().join(",")));
            for (k, (h, _)) in &self.subs {
                s.push_str(&format!("    {:<20}{}\n", k, h));
            }
            s.push('\n');
        }
        s.push_str("options:\n  -h, --help            show this help message and exit\n");
        for o in &self.opts {
            let names = match &o.short {
                Some(sh) => format!("{}, {}", sh, o.long),
                None => o.long.clone(),
            };
            let names = match &o.kind {
                Kind::Flag => names,
                Kind::Value { metavar, choices, .. } => {
                    let mv = if choices.is_empty() { metavar.clone() } else { format!("{{{}}}", choices.join(",")) };
                    format!("{} {}", names, mv)
                }
            };
            if names.len() <= 20 {
                s.push_str(&format!("  {:<22}{}\n", names, o.help));
            } else {
                s.push_str(&format!("  {}\n                        {}\n", names, o.help));
            }
        }
        s
    }

    fn fail(&self, msg: &str) -> Outcome {
        eprintln!("{}\n{}: error: {}", self.usage(), self.prog, msg);
        Outcome::Exit(2)
    }

    pub fn parse(&self, argv: &[String]) -> Outcome {
        let mut out = Args::default();
        for o in &self.opts {
            match &o.kind {
                Kind::Flag => {
                    out.flags.insert(o.dest.clone(), false);
                }
                Kind::Value { .. } => {
                    if let Some(d) = &o.default {
                        out.values.insert(o.dest.clone(), d.clone());
                    }
                }
            }
        }
        let mut seen_groups: IndexMap<usize, String> = IndexMap::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if a == "-h" || a == "--help" {
                println!("{}", self.help());
                return Outcome::Exit(0);
            }
            if a.starts_with('-') && a.len() > 1 {
                let (name, inline) = match a.split_once('=') {
                    Some((n, v)) if a.starts_with("--") => (n.to_string(), Some(v.to_string())),
                    _ => (a.clone(), None),
                };
                // 允许 argparse 风格的长选项唯一前缀缩写
                let mut cands: Vec<&Opt> = self.opts.iter().filter(|o| o.long == name || o.short.as_deref() == Some(&name)).collect();
                if cands.is_empty() && name.starts_with("--") {
                    cands = self.opts.iter().filter(|o| o.long.starts_with(&name)).collect();
                    if cands.len() > 1 {
                        let names: Vec<String> = cands.iter().map(|o| o.long.clone()).collect();
                        return self.fail(&format!("ambiguous option: {} could match {}", name, names.join(", ")));
                    }
                }
                let Some(o) = cands.first() else {
                    return self.fail(&format!("unrecognized arguments: {}", argv[i..].join(" ")));
                };
                if let Some(g) = o.group {
                    if let Some(prev) = seen_groups.get(&g) {
                        if prev != &o.long {
                            return self.fail(&format!("argument {}: not allowed with argument {}", o.long, prev));
                        }
                    }
                    seen_groups.insert(g, o.long.clone());
                }
                match &o.kind {
                    Kind::Flag => {
                        if let Some(v) = inline {
                            return self.fail(&format!(
                                "argument {}: ignored explicit argument '{}'",
                                Self::names(o),
                                v
                            ));
                        }
                        out.flags.insert(o.dest.clone(), true);
                    }
                    Kind::Value { int, choices, metavar, .. } => {
                        let v = match inline {
                            Some(v) => v,
                            None => {
                                i += 1;
                                match argv.get(i) {
                                    Some(v) if !(v.starts_with('-') && v.len() > 1 && v.parse::<f64>().is_err()) => v.clone(),
                                    _ => {
                                        let _ = metavar;
                                        return self.fail(&format!("argument {}: expected one argument", Self::names(o)));
                                    }
                                }
                            }
                        };
                        if *int && v.parse::<i64>().is_err() {
                            return self.fail(&format!("argument {}: invalid int value: '{}'", Self::names(o), v));
                        }
                        if !choices.is_empty() && !choices.contains(&v) {
                            let ch: Vec<String> = choices.iter().map(|c| format!("'{}'", c)).collect();
                            return self.fail(&format!(
                                "argument {}: invalid choice: '{}' (choose from {})",
                                Self::names(o),
                                v,
                                ch.join(", ")
                            ));
                        }
                        out.values.insert(o.dest.clone(), v);
                    }
                }
                i += 1;
                continue;
            }
            if !self.subs.is_empty() {
                let Some((_, sp)) = self.subs.get(a) else {
                    let ch: Vec<String> = self.subs.keys().map(|c| format!("'{}'", c)).collect();
                    return self.fail(&format!("argument cmd: invalid choice: '{}' (choose from {})", a, ch.join(", ")));
                };
                return match sp.parse(&argv[i + 1..]) {
                    Outcome::Ok(mut sub) => {
                        sub.cmd = Some(a.clone());
                        for (k, v) in out.values {
                            sub.values.entry(k).or_insert(v);
                        }
                        Outcome::Ok(sub)
                    }
                    e => e,
                };
            }
            return self.fail(&format!("unrecognized arguments: {}", argv[i..].join(" ")));
        }
        if self.sub_required && !self.subs.is_empty() {
            return self.fail("the following arguments are required: cmd");
        }
        Outcome::Ok(out)
    }

    fn names(o: &Opt) -> String {
        match &o.short {
            Some(s) => format!("{}/{}", s, o.long),
            None => o.long.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn expect_ok(outcome: Outcome) -> Args {
        match outcome {
            Outcome::Ok(args) => args,
            Outcome::Exit(code) => panic!("expected Ok, got Exit({code})"),
        }
    }

    fn expect_exit(outcome: Outcome, expected: i32) {
        match outcome {
            Outcome::Exit(code) => assert_eq!(code, expected),
            Outcome::Ok(args) => panic!("expected Exit({expected}), got Ok({args:?})"),
        }
    }

    #[test]
    fn boolean_flags_reject_explicit_inline_values() {
        let mut p = Parser::new("fai", "test");
        p.flag("--chat-only", None, "chat only")
            .flag("--yes", Some("-y"), "non-interactive");

        let default_args = expect_ok(p.parse(&argv(&[])));
        assert!(!default_args.flag("chat_only"));
        assert!(!default_args.flag("yes"));

        let on = expect_ok(p.parse(&argv(&["--chat-only", "-y"])));
        assert!(on.flag("chat_only"));
        assert!(on.flag("yes"));

        expect_exit(p.parse(&argv(&["--chat-only=false"])), 2);
        expect_exit(p.parse(&argv(&["--yes=0"])), 2);
        expect_exit(p.parse(&argv(&["--yes="])), 2);
        expect_exit(p.parse(&argv(&["--chat=false"])), 2);
    }

    #[test]
    fn value_options_defaults_ints_and_choices() {
        let mut p = Parser::new("fai", "test");
        p.value_full("--host", None, "host", Some("127.0.0.1"), false, &[], None)
            .value_full("--port", Some("-p"), "port", Some("27015"), true, &[], None)
            .value_full("--count", Some("-c"), "count", None, true, &[], None)
            .value_full("--mode", None, "mode", Some("ghost"), false, &["ghost", "character", "instant"], None);

        let def = expect_ok(p.parse(&argv(&[])));
        assert_eq!(def.get("host"), Some("127.0.0.1"));
        assert_eq!(def.int("port"), Some(27015));
        assert_eq!(def.int("count"), None);
        assert_eq!(def.get("mode"), Some("ghost"));

        let separate = expect_ok(p.parse(&argv(&["--host", "10.0.0.2", "-p", "27020", "--mode", "character"])));
        assert_eq!(separate.get("host"), Some("10.0.0.2"));
        assert_eq!(separate.int("port"), Some(27020));
        assert_eq!(separate.get("mode"), Some("character"));

        let inline = expect_ok(p.parse(&argv(&["--host=localhost", "--port=28000", "-c", "-5", "--mode=instant"])));
        assert_eq!(inline.get("host"), Some("localhost"));
        assert_eq!(inline.int("port"), Some(28000));
        assert_eq!(inline.int("count"), Some(-5));
        assert_eq!(inline.get("mode"), Some("instant"));

        expect_exit(p.parse(&argv(&["--host"])), 2);
        expect_exit(p.parse(&argv(&["--host", "--port", "27015"])), 2);
        expect_exit(p.parse(&argv(&["--port", "not-an-int"])), 2);
        expect_exit(p.parse(&argv(&["--port=abc"])), 2);
        expect_exit(p.parse(&argv(&["--mode", "creative"])), 2);
        expect_exit(p.parse(&argv(&["--mode=creative"])), 2);
    }

    #[test]
    fn mutually_exclusive_flags_and_subcommands() {
        let mut sub = Parser::new("fai setup", "setup");
        sub.flag("--enable-client-rcon", None, "enable")
            .flag("--disable-client-rcon", None, "disable")
            .mutex_last(2)
            .value("--out", "output");

        let mut root = Parser::new("fai", "root");
        root.value("--config", "config path")
            .sub("setup", "run setup", sub);

        expect_exit(root.parse(&argv(&[])), 2);
        expect_exit(root.parse(&argv(&["unknown"])), 2);

        let ok = expect_ok(root.parse(&argv(&["--config", "custom.toml", "setup", "--enable-client-rcon", "--out=dist"])));
        assert_eq!(ok.cmd.as_deref(), Some("setup"));
        assert_eq!(ok.get("config"), Some("custom.toml"));
        assert!(ok.flag("enable_client_rcon"));
        assert!(!ok.flag("disable_client_rcon"));
        assert_eq!(ok.get("out"), Some("dist"));

        let disable = expect_ok(root.parse(&argv(&["setup", "--disable-client-rcon"])));
        assert!(disable.flag("disable_client_rcon"));
        assert!(!disable.flag("enable_client_rcon"));

        expect_exit(
            root.parse(&argv(&["setup", "--enable-client-rcon", "--disable-client-rcon"])),
            2,
        );
        expect_exit(root.parse(&argv(&["setup", "--enable-client-rcon=false"])), 2);
    }
}
