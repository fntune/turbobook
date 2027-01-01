use super::*;
#[cfg(not(feature = "mac-app-store"))]
use std::path::PathBuf;
#[cfg(not(feature = "mac-app-store"))]
use turbobook::agent_runtime::CliAgent;
#[cfg(not(feature = "mac-app-store"))]
use turbobook::guided::fx;
use turbobook::hosting::SshConnection;

#[cfg(not(feature = "mac-app-store"))]
pub(super) struct Connections {
    path: Option<PathBuf>,
    installed: Vec<AdapterConfig>,
    destination: Entity<InputState>,
    executable: Entity<InputState>,
    notebook: Entity<InputState>,
    busy: bool,
    local_result: Option<String>,
    remote_result: Option<String>,
}

#[cfg(feature = "mac-app-store")]
pub(super) struct Connections;

impl Connections {
    pub(super) fn new(
        remote: Option<SshConnection>,
        window: &mut Window,
        cx: &mut Context<Settings>,
    ) -> Self {
        #[cfg(feature = "mac-app-store")]
        {
            let _ = (remote, window, cx);
            Self
        }
        #[cfg(not(feature = "mac-app-store"))]
        {
            let (host, program) = remote
                .map(|r| (r.destination, r.executable.display().to_string()))
                .unwrap_or_default();
            Self {
                path: fx::detect(),
                installed: CliAgent::installed(),
                destination: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("user@host or Tailscale name")
                        .default_value(host)
                }),
                executable: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Absolute Turbobook path on host")
                        .default_value(program)
                }),
                notebook: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Absolute notebook path or blank for a new notebook")
                }),
                busy: false,
                local_result: None,
                remote_result: None,
            }
        }
    }
}

#[cfg(not(feature = "mac-app-store"))]
impl Settings {
    fn ssh_location(&self, cx: &App) -> SshConnection {
        SshConnection {
            destination: self.connections.destination.read(cx).value().trim().into(),
            executable: PathBuf::from(self.connections.executable.read(cx).value().trim()),
        }
    }

    fn test_host(&mut self, open: bool, cx: &mut Context<Self>) {
        let host = self.ssh_location(cx);
        let path = PathBuf::from(self.connections.notebook.read(cx).value().trim());
        let path = (!path.as_os_str().is_empty()).then_some(path);
        if open && path.as_ref().is_some_and(|p| !p.is_absolute()) {
            self.connections.remote_result =
                Some("Enter the full notebook path on the host.".into());
            cx.notify();
            return;
        }
        self.connections.busy = true;
        self.connections.remote_result = Some("Checking the SSH connection…".into());
        cx.notify();
        let probe = host.clone();
        let task = cx.background_spawn(async move { probe.test() });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |s, cx| {
                s.connections.busy = false;
                s.connections.remote_result = Some(match result {
                    Ok(status) => {
                        let mut prefs = Preferences::current(cx);
                        prefs.remote = Some(host.clone());
                        match prefs.save(cx) {
                            Err(err) => format!("Could not save the connection. {err}"),
                            Ok(outcome) => {
                                if open {
                                    crate::open_remote_notebook(host, path, cx);
                                }
                                if let Some(warning) = outcome.durability_warning() {
                                    format!(
                                        "Connected · Turbobook {} · Agents found {} ({warning})",
                                        status.version,
                                        status.agents.len() + usize::from(status.fx.is_some())
                                    )
                                } else {
                                    format!(
                                        "Connected · Turbobook {} · Agents found {}",
                                        status.version,
                                        status.agents.len() + usize::from(status.fx.is_some())
                                    )
                                }
                            }
                        }
                    }
                    Err(err) => format!("SSH connection failed. {err:#}"),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn select_cli(&mut self, cli: CliAgent, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        prefs.default_cli = Some(cli);
        self.connections.local_result = Some(match prefs.save(cx) {
            Ok(crate::preferences::PersistOutcome::Synced) => {
                format!("{} is the default for new conversations.", cli.label())
            }
            Ok(crate::preferences::PersistOutcome::ReplacedWithoutDirSync(warning)) => warning,
            Err(error) => format!("Could not save the agent. {error}"),
        });
        cx.notify();
    }

    fn test_cli(&mut self, cli: CliAgent, cx: &mut Context<Self>) {
        let Some(agent) = cli.detect() else {
            self.connections.local_result = Some(format!("Install {} first.", cli.label()));
            cx.notify();
            return;
        };
        self.connections.busy = true;
        self.connections.local_result = Some(format!("Waiting for {}…", cli.label()));
        cx.notify();
        let task = cx.background_spawn(async move { cli.test(&agent.executable) });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |s, cx| {
                s.connections.busy = false;
                s.connections.local_result =
                    Some(result.unwrap_or_else(|e| format!("{} · {e}", cli.label())));
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_in_cli(&mut self, cli: CliAgent, cx: &mut Context<Self>) {
        self.connections.local_result = Some(
            (|| -> anyhow::Result<String> {
                let program = cli
                    .detect()
                    .ok_or_else(|| anyhow::anyhow!("Install {} first.", cli.label()))?
                    .executable;
                let profile = if cli == CliAgent::Grok {
                    let home = quote(&CliAgent::grok_home()?.display().to_string());
                    format!("export HOME={home} GROK_HOME={home}/.grok\n")
                } else {
                    String::new()
                };
                let command = format!(
                    "{profile}cd \"$HOME\" || exit 1\nexec {} {}",
                    quote(&program.display().to_string()),
                    cli.login_args()
                );
                open_login_terminal(&format!("Connect {}.command", cli.label()), &command)?;
                Ok(format!(
                    "Finish {} sign-in in Terminal, then select Test.",
                    cli.label()
                ))
            })()
            .unwrap_or_else(|e| e.to_string()),
        );
        cx.notify();
    }

    fn cli_rows(&self, colors: Colors, cx: &Context<Self>) -> Div {
        let mut rows = div().flex().flex_col().gap_2();
        let default = Preferences::current(cx).default_cli;
        for (i, cli) in CliAgent::ALL.into_iter().enumerate() {
            let found = self
                .connections
                .installed
                .iter()
                .any(|a| a.cli == Some(cli));
            let disabled = self.connections.busy || !found;
            let active = default == Some(cli);
            let row = div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_1().child(cli.label()));
            rows = rows.child(if found {
                row.child(
                    Button::new(("cli-connect", i))
                        .small()
                        .label(if active { "Default" } else { "Set default" })
                        .accessibility_label(if active {
                            format!("{} is the default agent", cli.label())
                        } else {
                            format!("Set {} as the default agent", cli.label())
                        })
                        .selected(active)
                        .disabled(disabled || active)
                        .on_click(cx.listener(move |s, _, _, cx| s.select_cli(cli, cx))),
                )
                .child(
                    Button::new(("cli-test", i))
                        .small()
                        .label("Test")
                        .disabled(disabled)
                        .accessibility_label(format!("Test {}", cli.label()))
                        .on_click(cx.listener(move |s, _, _, cx| s.test_cli(cli, cx))),
                )
                .child(
                    Button::new(("cli-sign-in", i))
                        .small()
                        .label("Sign in")
                        .disabled(disabled)
                        .accessibility_label(format!("Sign in to {}", cli.label()))
                        .on_click(cx.listener(move |s, _, _, cx| s.sign_in_cli(cli, cx))),
                )
            } else {
                row.child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child(format!("{} not found", cli.program())),
                )
            });
        }
        rows
    }

    fn test_fx(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = fx::detect() else {
            self.connections.local_result = Some("Install fx from fx.sh, then test again.".into());
            cx.notify();
            return;
        };
        self.connections.path = Some(path.clone());
        self.connections.busy = true;
        self.connections.local_result = Some("Checking fx on this Mac…".into());
        cx.notify();
        let probe = path.clone();
        let task = cx.background_spawn(async move { fx::test(&probe) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.connections.busy = false;
                s.connections.local_result = Some(match result {
                    Ok(status) if connect => {
                        let agent = fx::adapter(path);
                        let mut prefs = Preferences::current(cx);
                        prefs.adapter = Some(agent.clone());
                        prefs.default_cli = None;
                        match prefs.save(cx) {
                            Ok(outcome) => {
                                s.executable.update(cx, |i, cx| {
                                    i.set_value(agent.executable.display().to_string(), w, cx)
                                });
                                s.arguments = agent
                                    .arguments
                                    .into_iter()
                                    .map(|arg| Self::argument(arg, w, cx))
                                    .collect();
                                outcome.into_durability_warning().unwrap_or(status)
                            }
                            Err(err) => format!("Failed to save fx. {err}"),
                        }
                    }
                    Ok(status) => status,
                    Err(err) => format!("{err:#}"),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn test_host_fx(&mut self, sign_in: bool, cx: &mut Context<Self>) {
        let host = self.ssh_location(cx);
        self.connections.busy = true;
        self.connections.remote_result = Some(format!("Checking fx on {}…", host.destination));
        cx.notify();
        let probe = host.clone();
        let task = cx.background_spawn(async move { probe.test_fx() });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.connections.busy = false;
                this.connections.remote_result = Some(match result {
                    Ok(status) if sign_in => {
                        let remote = format!("FX_HOME={} exec {} login",
                            quote(&status.profile.display().to_string()),
                            quote(&status.executable.display().to_string()));
                        let command = format!(
                            "exec /usr/bin/ssh -t -o StrictHostKeyChecking=yes -o ClearAllForwardings=yes -o ForwardAgent=no -o ForwardX11=no -- {} {}",
                            quote(&host.destination), quote(&remote)
                        );
                        open_login_terminal("Connect remote fx.command", &command)
                            .map(|()| format!("Finish sign-in on {}, then test remote fx.", host.destination))
                            .unwrap_or_else(|error| error.to_string())
                    }
                    Ok(status) => match status.check {
                        Ok(ready) => {
                            crate::agent_ui::Project::use_remote_fx(&host, &status.executable, cx);
                            ready
                        }
                        Err(error) => format!("{error} Sign in on {}.", host.destination),
                    },
                    Err(error) => format!("Could not check fx on {}. {error:#}", host.destination),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_in_fx(&mut self, cx: &mut Context<Self>) {
        self.connections.local_result = Some(
            (|| -> anyhow::Result<String> {
                let exe =
                    fx::detect().ok_or_else(|| anyhow::anyhow!("Install fx from fx.sh first."))?;
                let home = fx::prepare()?;
                let home = quote(&home.display().to_string());
                let command = format!(
                    "cd {home} || exit 1\nFX_HOME={home} exec {} login",
                    quote(&exe.display().to_string())
                );
                open_login_terminal("Connect fx.command", &command)?;
                Ok("Finish sign-in in Terminal, then select Connect.".into())
            })()
            .unwrap_or_else(|e| e.to_string()),
        );
        cx.notify();
    }
}

impl Settings {
    pub(super) fn connections_view(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let hint = |s: &'static str| div().text_xs().text_color(colors.muted).child(s);
        let section = || {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_3()
                .rounded(px(11.))
                .bg(colors.card_fill(false))
                .border_1()
                .border_color(colors.hairline())
        };
        let buttons = || div().flex().flex_wrap().items_center().gap_2();

        #[cfg(feature = "mac-app-store")]
        {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    section()
                        .child("Compute")
                        .child(hint(
                            "The Mac App Store edition runs inside the macOS App Sandbox using the bundled Python runtime or Google Colab.",
                        ))
                        .child(buttons().child(
                            Button::new("connect-colab")
                                .small()
                                .label("Colab settings")
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.select_page(SettingsPage::Colab, cx)
                                })),
                        )),
                )
                .child(
                    section()
                        .child("Sandboxed edition")
                        .child(hint(
                            "Local CLI agents, Terminal sign-in, Docker sandboxes, external Python interpreters, and SSH host connections require the direct macOS download.",
                        )),
                )
        }

        #[cfg(not(feature = "mac-app-store"))]
        {
            let busy = self.connections.busy;
            let status = |text: &String| {
                div()
                    .text_xs()
                    .text_color(colors.foreground)
                    .child(text.clone())
            };
            div().flex().flex_col().gap_2()
            .child(section().child("Notebook agents · This Mac")
                .child(self.cli_rows(colors, cx))
                .child(hint("Test sends a short connection check to the model. It excludes notebook data. Grok Build uses a separate sign-in."))
                .child(div().h(px(1.)).bg(colors.hairline()))
                .child(div().text_xs().text_color(colors.muted).child(self.connections.path.as_ref().map_or_else(||"Install fx from fx.sh to connect.".into(),|p|format!("fx · {}",p.display()))))
                .child(buttons()
                    .child(Button::new("connect-fx").small().primary().disabled(busy).label("Connect").on_click(cx.listener(|s,_,w,cx|s.test_fx(true,w,cx))))
                    .child(Button::new("test-fx").small().disabled(busy).label("Test connection").on_click(cx.listener(|s,_,w,cx|s.test_fx(false,w,cx))))
                    .child(Button::new("sign-in-fx").small().disabled(busy).label("Sign in").on_click(cx.listener(|s,_,_,cx|s.sign_in_fx(cx)))))
                .children(self.connections.local_result.as_ref().map(status))
                .child(hint("The model receives the context you share and requested results. Turbo remembers each project and connection.")))
            .child(section().child("Compute")
                .child(hint("Choose Python, Local sandbox or Colab in the notebook kernel menu. A separate process can still share files, network access and GPU resources. The local Docker sandbox has no host folder or external network."))
                .child(buttons().child(Button::new("connect-colab").small().label("Colab settings").on_click(cx.listener(|s,_,_,cx|s.select_page(SettingsPage::Colab,cx))))))
            .child(section().child("Remote computer · SSH")
                .child(hint("Use a trusted host. The agent and sign-in stay there. Choose a detected agent in the notebook."))
                .child(Input::new(&self.connections.destination).aria_label("SSH host"))
                .child(Input::new(&self.connections.executable).aria_label("Host executable"))
                .child(Input::new(&self.connections.notebook).aria_label("Host notebook path"))
                .child(buttons().child(Button::new("test-host").small().disabled(busy).label("Test host").on_click(cx.listener(|s,_,_,cx|s.test_host(false,cx))))
                    .child(Button::new("open-host").small().disabled(busy).label("Open remote notebook").on_click(cx.listener(|s,_,_,cx|s.test_host(true,cx))))
                    .child(Button::new("test-host-fx").small().disabled(busy).label("Test remote fx").on_click(cx.listener(|s,_,_,cx|s.test_host_fx(false,cx))))
                    .child(Button::new("sign-in-host-fx").small().disabled(busy).label("Sign in on host").on_click(cx.listener(|s,_,_,cx|s.test_host_fx(true,cx)))))
                .children(self.connections.remote_result.as_ref().map(status)))
            .child(section().child(self.local_agent(colors,cx)).children(self.notice.as_ref().map(status)))
        }
    }
}

#[cfg(not(feature = "mac-app-store"))]
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(not(feature = "mac-app-store"))]
fn open_login_terminal(name: &str, command: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let script = crate::preferences::data_dir()?.join(name);
    turbobook::write_atomic(&script, format!("#!/bin/sh\n{command}\n").as_bytes())?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
    let status = std::process::Command::new("/usr/bin/open")
        .arg(&script)
        .status()?;
    anyhow::ensure!(
        status.success(),
        "Terminal could not open the sign-in window."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, test::TestWindowExt as _};

    #[cfg(not(feature = "mac-app-store"))]
    #[gpui_kit::test]
    fn connections_show_remote_open_and_agent_controls(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(680.), px(780.)), |window, cx| {
            Settings::new(SettingsPage::LocalAgent, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for id in ["test-host", "open-host", "test-host-fx", "sign-in-host-fx"] {
                assert!(window.try_find(id).is_some(), "{id}");
            }
        })
        .unwrap();
    }

    #[cfg(feature = "mac-app-store")]
    #[gpui_kit::test]
    fn connections_hide_unsandboxed_controls_in_mac_app_store(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(680.), px(780.)), |window, cx| {
            Settings::new(SettingsPage::LocalAgent, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("connect-colab").is_some());
            for id in [
                "test-host",
                "open-host",
                "test-host-fx",
                "sign-in-host-fx",
                "connect-fx",
            ] {
                assert!(window.try_find(id).is_none(), "{id} should be hidden");
            }
        })
        .unwrap();
    }
}
