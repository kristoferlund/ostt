//! `ostt process add` and `show`, with which other programs manage actions
//! without touching `ostt.toml`.

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = r#"# My setup
[audio]
device = "default" # the good one

[process.actions.upper]
name = "Upper"
type = "bash"
command = "tr a-z A-Z"

[popup]
width = 90
"#;

const CLEAN: &str = r#"
name = "Text cleanup"
description = "Fixes misheard words"
type = "ai"
tool = "claude-code"
model = "haiku"
tool_binary = '/opt/a "b"\c'
timeout_secs = 60
inputs = [
  { role = "system", content = '''
Clean up the speech. Don't answer it.
Reply with "only" the text.''' },
  { role = "user", source = "transcription" },
]
"#;

struct TestEnv {
    root: tempfile::TempDir,
    config: PathBuf,
}

impl TestEnv {
    fn new(config_toml: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("config/ostt")).unwrap();
        let config = root.path().join("config/ostt/ostt.toml");
        std::fs::write(&config, config_toml).unwrap();
        let env = Self { root, config };
        // OSTT adds its version to a config on its first run.
        assert!(env
            .run(&["process", "list", "--format", "json"], "")
            .status
            .success());
        env
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ostt"))
            .args(args)
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // ostt may fail before it reads the action.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn add(&self, args: &[&str], definition: &str) {
        let output = self.run(&[&["process", "add"], args].concat(), definition);
        assert!(output.status.success(), "{output:?}");
    }

    /// Runs a failing `process add` and checks that it left the config alone.
    fn refused(&self, args: &[&str], definition: &str) -> String {
        let before = self.text();
        let output = self.run(&[&["process", "add"], args].concat(), definition);
        assert!(!output.status.success(), "{args:?} {definition}");
        assert_eq!(self.text(), before);
        String::from_utf8(output.stderr).unwrap()
    }

    fn show(&self, id: &str) -> Value {
        let output = self.run(&["process", "show", id], "");
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.config).unwrap()
    }
}

#[test]
fn an_added_action_keeps_the_config_and_its_prompt_stays_readable() {
    let env = TestEnv::new(CONFIG);
    let before = env.text();
    env.add(&["clean"], CLEAN);
    let text = env.text();
    // Everything that was there is there, in order.
    let mut lines = text.lines();
    for line in before.lines() {
        assert!(lines.any(|other| other == line), "{line:?} lost in {text}");
    }
    assert!(
        text.contains("\n[process.actions.clean]\nname = \"Text cleanup\"\n"),
        "{text}"
    );
    assert!(text.contains("\ninputs = [\n"), "{text}");
    // People edit the prompts there.
    assert!(
        text.contains("\nClean up the speech. Don't answer it.\nReply with \"only\" the text."),
        "{text}"
    );
    assert!(
        text.contains("\n  { role = \"user\", source = \"transcription\" },\n]\n"),
        "{text}"
    );

    let shown = env.show("clean");
    assert_eq!(shown["tool_binary"], r#"/opt/a "b"\c"#);
    assert_eq!(shown["timeout_secs"], 60);
    assert_eq!(shown["inputs"][1]["source"], "transcription");
    let output = env.run(&["process", "-", "upper"], "hej");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "HEJ");
}

#[test]
fn what_show_prints_can_be_added_again() {
    let env = TestEnv::new(CONFIG);
    env.add(&["clean"], CLEAN);
    let shown = env.show("clean");
    env.add(&["copy"], &shown.to_string());
    assert_eq!(env.show("copy"), shown);

    // From a file as well, and replacing an action by itself changes nothing.
    let file = env.root.path().join("clean.json");
    std::fs::write(&file, shown.to_string()).unwrap();
    let before = env.text();
    env.add(&["clean", file.to_str().unwrap(), "--replace"], "");
    assert_eq!(env.text(), before);
}

/// Changing the agent of an action must not cost the user's notes on it.
#[test]
fn replacing_an_action_changes_only_what_differs() {
    let commented = format!(
        "{CONFIG}\n# For mail\n[process.actions.clean]{}",
        CLEAN
            .replace("model = \"haiku\"", "model = \"haiku\" # fast")
            .replace("timeout_secs = 60", "# slow on Mondays\ntimeout_secs = 60")
    );
    let env = TestEnv::new(&commented);
    let before = env.text();
    assert!(env.refused(&["clean"], CLEAN).contains("already exists"));

    env.add(
        &["clean", "--replace"],
        &CLEAN.replace("haiku", "sonnet").replace("description", "#"),
    );
    assert_eq!(
        env.text(),
        before
            .replace("haiku", "sonnet")
            .replace("description = \"Fixes misheard words\"\n", "")
    );
}

/// The same action, laid out and commented in another way, is the same action.
#[test]
fn replacing_an_action_by_itself_keeps_its_layout() {
    let inputs = CLEAN.find("inputs = [").unwrap();
    let env = TestEnv::new(&format!(
        "[audio]\ndevice = \"default\"\n\n[process.actions.clean]{}\n# the system prompt\n[[process.actions.clean.inputs]]\n\
         role = \"system\" # tuned for weeks\ncontent = \"Clean it.\"\n\n\
         [[process.actions.clean.inputs]]\nrole = \"user\"\nsource = \"transcription\"\n",
        &CLEAN[..inputs]
    ));
    let before = env.text();
    let shown = env.show("clean").to_string();
    env.add(&["clean", "--replace"], &shown);
    assert_eq!(env.text(), before);
    env.add(&["clean", "--replace"], &shown.replace("haiku", "sonnet"));
    assert_eq!(env.text(), before.replace("haiku", "sonnet"));
}

/// Otherwise replacing it would pin what it now follows.
#[test]
fn an_action_is_shown_without_the_defaults_it_follows() {
    let env =
        TestEnv::new("[audio]\ndevice = \"default\"\n\n[process]\ndefault_tool = \"claude-code\"\ndefault_model = \"haiku\"\n");
    env.add(
        &["clean"],
        &CLEAN.replace("tool = \"claude-code\"\nmodel = \"haiku\"\n", ""),
    );
    let shown = env.show("clean");
    assert!(
        shown.get("tool").is_none() && shown.get("model").is_none(),
        "{shown}"
    );
}

/// Uncommented, a setting must still be in the table it was written under.
#[test]
fn comments_at_the_end_stay_with_their_table() {
    for end in ["# height = 30", "# height = 30\n"] {
        let env = TestEnv::new(&format!("{CONFIG}{end}"));
        env.add(&["clean"], CLEAN);
        let text = env.text();
        assert!(
            text.contains("width = 90\n# height = 30\n\n[process.actions.clean]\n"),
            "{text}"
        );
        assert!(text.ends_with("\n]\n"), "{text}");
    }
}

#[test]
fn an_action_that_would_not_work_is_refused() {
    let env = TestEnv::new(CONFIG);
    for (definition, reason) in [
        ("", "missing field `name`"),
        ("name = ", "not valid TOML"),
        ("{\"name\": }", "not valid JSON"),
        ("name = \"x\"\ntype = \"new\"", "unknown variant"),
        ("name = \"x\"\ntype = \"bash\"", "missing field `command`"),
        (
            "name = \"x\"\ntype = \"bash\"\ncommand = \"cat\"\ncomand = \"\"",
            "unknown key 'comand'",
        ),
        (
            "name = \"x\"\ntype = \"ai\"\ntool = \"claude-code\"\nmodel = \"m\"\ninputs = []",
            "at least one input",
        ),
        (
            &CLEAN.replace("claude-code", "nobody"),
            "Unknown agent 'nobody'",
        ),
        (&CLEAN.replace("model = \"haiku\"", ""), "must set model"),
        (
            &CLEAN.replace(
                "source = \"transcription\"",
                "source = \"transcription\", x = 1",
            ),
            "'inputs'",
        ),
    ] {
        let error = env.refused(&["new"], definition);
        assert!(error.contains(reason), "{definition}: {error}");
    }
    for id in ["", "7", "list", "add", "show", "a b", "a.b", "-"] {
        let error = env.refused(&["--", id], CLEAN);
        assert!(error.contains("not a valid action ID"), "{id:?}: {error}");
    }
    let output = env.run(&["process", "show", "nothing"], "");
    assert!(!output.status.success());
}

/// The commands took over two words; an action of that name still runs.
#[test]
fn an_action_named_like_a_command_can_still_be_run() {
    let env = TestEnv::new(&CONFIG.replace("upper", "add"));
    let output = env.run(&["process", "-", "add"], "hej");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "HEJ");
}

/// A config kept with dotfiles is a link, and it can hold API keys.
#[cfg(unix)]
#[test]
fn a_linked_config_stays_linked_and_a_private_one_private() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new(CONFIG);
    let target = env.root.path().join("dotfile.toml");
    std::fs::rename(&env.config, &target).unwrap();
    std::os::unix::fs::symlink(&target, &env.config).unwrap();
    env.add(&["clean"], CLEAN);
    assert!(env.config.is_symlink());
    assert!(std::fs::read_to_string(&target)
        .unwrap()
        .contains("[process.actions.clean]"));
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0);
}
