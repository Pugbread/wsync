// views/settings.js — Design 8.2's settings surface.
//
// Real end to end: Appearance (the theme engine), project folders (the
// native picker plus persistence), the served-projects table, and **Secrets**
// — the Open Cloud API key, held in the OS keychain with a 0600 file fallback.
// What is left calls its real host command, receives `not_implemented`, and
// says so in place: a settings screen that silently accepts input it cannot
// store would be worse than one that admits the gap.

import { el, icon, plural, relativeTime } from "./dom.js";

export function mountSettings(root, api) {
  const scroll = el("div", { class: "view-scroll" });
  const layout = el("div", { class: "settings-layout" });

  scroll.append(
    el(
      "div",
      { class: "view-head" },
      el(
        "div",
        {},
        el("h1", { class: "view-title", text: "Settings" }),
        el("p", {
          class: "view-sub",
          text: "Manage your workspace, project folders, and Studio plugin.",
        }),
      ),
    ),
    layout,
  );
  root.append(scroll);

  // ------------------------------------------------------------ appearance --

  const themeGrid = el("div", { class: "theme-grid" });

  function renderThemes() {
    const current = api.getAppearanceTheme();
    themeGrid.replaceChildren(
      ...api.themeOptions.map((option) =>
        el(
          "button",
          {
            class: "theme-option",
            type: "button",
            "aria-pressed": current === option.id ? "true" : "false",
            on: {
              click: () => {
                api.setAppearanceTheme(option.id);
                renderThemes();
                api.setStatus(`Appearance: ${option.label}.`, "ok");
              },
            },
          },
          el(
            "span",
            { class: "theme-preview", data: { preview: option.id }, "aria-hidden": "true" },
            el("span", { class: "theme-preview-rail" }),
            el(
              "span",
              { class: "theme-preview-body" },
              el("span", { class: "theme-preview-line" }),
              el("span", { class: "theme-preview-line" }),
              el("span", { class: "theme-preview-line" }),
            ),
          ),
          el("span", { class: "theme-option-label", text: option.label }),
          el("span", { class: "theme-option-desc", text: option.description }),
        ),
      ),
    );
  }

  renderThemes();
  layout.append(section("Appearance", "Applies immediately and is remembered.", themeGrid));

  // -------------------------------------------------------- project folders --

  const folderList = el("div", { class: "sync-folders", role: "list", "aria-label": "Project folders" });
  const folderStatus = el("div", { class: "sync-folder-status", role: "status" });
  const addFolder = el(
    "button",
    { class: "btn btn-primary", type: "button", on: { click: () => editFolders("add") } },
    icon("folder", 14), "Add folder",
  );
  const recheck = el(
    "button",
    { class: "btn btn-sm", type: "button", on: { click: () => editFolders("refresh") } },
    icon("refresh", 14), "Refresh",
  );
  let folderBusy = false;

  function renderProjectsRoot() {
    const folders = api.getProjectFolders();
    const broker = api.getBrokerStatus();
    addFolder.disabled = folderBusy;
    recheck.disabled = folderBusy;
    recheck.hidden = folders.length === 0 || (broker?.running && folders.every((folder) => folder.available));
    folderList.replaceChildren();
    for (const [index, folder] of folders.entries()) {
      const action = (label, kind, disabled = false) =>
        el("button", {
          type: "button", class: "btn btn-sm", text: label, data: { action: kind },
          title: kind === "remove" ? "Remove this location from WSync. Files stay on disk." : null,
          "aria-label": label + " · " + folder.name, disabled: disabled || folderBusy,
          on: { click: () => editFolders(kind, folder) },
        });
      folderList.append(el(
        "div", { class: "sync-folder", role: "listitem" },
        el("div", { class: "sync-folder-icon" }, icon("folder", 17)),
        el("div", { class: "row-copy" },
          el("div", { class: "sync-folder-title" },
            el("strong", { text: folder.name, title: folder.name }),
            index === 0 ? el("span", { class: "chip", text: "Default" }) : null,
            !folder.available ? el("span", { class: "chip chip-warn", text: "Unavailable" }) : null,
          ),
          el("div", { class: "sync-folder-path", text: folder.path, title: folder.path }),
        ),
        el("div", { class: "row-actions" },
          index !== 0 ? action("Make default", "default", !folder.available) : null,
          action("Open", "open", !folder.available), action("Remove", "remove"),
        ),
      ));
    }

    const ready = broker?.running && folders.some((item) => item.available);
    folderStatus.dataset.ready = String(!!ready);
    folderStatus.textContent = ready
      ? folders[0]?.available ? "Ready for Studio" : "Default unavailable. Choose a folder in Studio."
      : folders.length ? (broker?.detail || "Check your folders") : "Add a folder to enable new syncs.";
  }

  async function editFolders(action, folder) {
    if (folderBusy) return;
    const restoreFocus = document.activeElement?.closest(".sync-folder, .sync-folder-bar") != null;
    const previousIndex = folder ? api.getProjectFolders().findIndex((item) => item.id === folder.id) : -1;
    folderBusy = true;
    renderProjectsRoot();
    try {
      if (action === "refresh") {
        await api.refreshBrokerStatus();
        return;
      }
      if (action === "open") {
        await api.revealProjectFolder(folder.id);
        return;
      }
      if (action === "add") {
        await api.addProjectFolder();
        api.setStatus("Project folder added.", "ok");
      } else if (action === "remove") {
        await api.removeProjectFolder(folder.id);
        api.setStatus("Folder removed from WSync. Files stayed in place.", "ok");
      } else {
        await api.defaultProjectFolder(folder.id);
        api.setStatus(folder.name + " is now the default folder.", "ok");
      }
    } catch (error) {
      if (!error?.isCancelled) {
        api.toast(action === "open" ? "Could not open folder" : "Could not update project folders", {
          kind: error?.isHostless ? "warn" : "err",
          body: error?.message ?? String(error),
        });
        await api.refreshBrokerStatus();
      }
    } finally {
      folderBusy = false;
      renderProjectsRoot();
      if (restoreFocus && root.isConnected && document.activeElement === document.body) {
        const current = api.getProjectFolders().findIndex((item) => item.id === folder?.id);
        const index = current >= 0 ? current : Math.min(previousIndex, folderList.children.length - 1);
        const row = folderList.children[index];
        const next = row?.querySelector("button[data-action=open]:enabled") ?? addFolder;
        next.focus({ preventScroll: true });
      }
    }
  }

  renderProjectsRoot();
  void api.refreshBrokerStatus().then(renderProjectsRoot);
  layout.append(
    section(
      "Project folders",
      "Choose one of these folders in Studio when you start a new sync. Existing projects stay where they are.",
      folderList,
      el("div", { class: "sync-folder-bar" }, folderStatus, el("div", { class: "row-actions" }, addFolder, recheck)),
    ),
  );

  // ---------------------------------------------------------------- secrets --

  // The host answers with a *status*, never the key: `{present, masked, store,
  // note}`. So this section shows what is true — that a key is set, which store
  // holds it, and the last few characters so two keys can be told apart — and
  // has no way to show more even if it wanted to.
  const SECRET_NAME = "openCloudApiKey";

  const secretInput = el("input", {
    class: "input",
    type: "password",
    placeholder: "Open Cloud API key",
    autocomplete: "off",
    spellcheck: "false",
    "aria-label": "Open Cloud API key",
    on: { input: () => renderSecretButtons() },
  });
  const secretNotice = el("div", { hidden: true });
  const secretStatus = el("div", { class: "row-sub", text: "Checking…" });
  const secretClearButton = el(
    "button",
    { class: "btn", type: "button", disabled: true, on: { click: clearSecret } },
    "Clear",
  );
  const secretSaveButton = el(
    "button",
    { class: "btn btn-primary", type: "button", disabled: true, on: { click: saveSecret } },
    "Save",
  );

  /** The last status the host gave us, or null before the first answer. */
  let secret = null;
  let secretBusy = false;

  const STORE_LABEL = {
    keychain: "macOS keychain",
    file: "0600 file store",
  };

  function renderSecret() {
    if (secret === null) {
      secretStatus.textContent = "Checking…";
    } else if (secret.present) {
      const where = STORE_LABEL[secret.store] ?? "an unknown store";
      secretStatus.textContent = `Set ${secret.masked ?? ""} · ${where}`.trim();
    } else {
      secretStatus.textContent = "Not set";
    }
    renderSecretButtons();
  }

  function renderSecretButtons() {
    secretSaveButton.disabled = secretBusy || secretInput.value.trim() === "";
    secretClearButton.disabled = secretBusy || secret === null || !secret.present;
    secretSaveButton.textContent = secretBusy ? "Working…" : "Save";
  }

  /**
   * One error renderer for all three calls, because the three failures a user
   * can actually hit read very differently: no host at all (browser preview),
   * a capability that is not built (`not_implemented`), and a store that
   * refused. Collapsing them into "error" would hide which one happened.
   */
  function reportSecretError(error) {
    if (error?.isHostless) {
      secretStatus.textContent = "Needs the WSync desktop host";
      showNotice(
        secretNotice,
        "warn",
        "Secrets are held by the desktop host, so they cannot be read or written in a browser preview.",
      );
      return;
    }
    showNotice(
      secretNotice,
      error?.isNotImplemented ? "warn" : "danger",
      error?.message ?? String(error),
    );
  }

  async function refreshSecret() {
    try {
      secret = await api.host.secretGet(SECRET_NAME);
      renderSecret();
      // A note on a *read* is the host explaining a degraded answer — a
      // keychain that would not open, say. Worth showing without a click.
      if (secret.note) showNotice(secretNotice, "warn", secret.note);
    } catch (error) {
      secret = null;
      renderSecretButtons();
      reportSecretError(error);
    }
  }

  async function saveSecret() {
    const value = secretInput.value;
    if (!value.trim()) {
      showNotice(secretNotice, "warn", "Enter a key before saving.");
      return;
    }
    secretBusy = true;
    renderSecretButtons();
    try {
      secret = await api.host.secretSet(SECRET_NAME, value);
      // Cleared on success only: a failed save should not also lose what was
      // typed, which for a pasted API key means fetching it again.
      secretInput.value = "";
      renderSecret();
      showNotice(
        secretNotice,
        secret.note ? "warn" : "ok",
        secret.note ??
          `Stored in the ${STORE_LABEL[secret.store] ?? "secret store"}. WSync keeps the key; this screen only ever shows ${secret.masked}.`,
      );
    } catch (error) {
      reportSecretError(error);
    } finally {
      secretBusy = false;
      renderSecretButtons();
    }
  }

  async function clearSecret() {
    secretBusy = true;
    renderSecretButtons();
    try {
      secret = await api.host.secretClear(SECRET_NAME);
      renderSecret();
      showNotice(
        secretNotice,
        secret.note ? "warn" : "ok",
        secret.note ?? "Cleared from the keychain and the file store.",
      );
    } catch (error) {
      reportSecretError(error);
    } finally {
      secretBusy = false;
      renderSecretButtons();
    }
  }

  renderSecret();
  void refreshSecret();

  layout.append(
    section(
      "Secrets",
      "Stored in the OS keychain, with a 0600 file fallback. The key is never put on a command line, never logged, and never returned to this screen — only its last few characters are.",
      el(
        "div",
        { class: "row" },
        el(
          "div",
          { class: "row-copy" },
          el("div", { class: "row-title", text: "Open Cloud API key" }),
          secretStatus,
        ),
        el("div", { class: "row-actions" }, secretClearButton),
      ),
      el(
        "div",
        { class: "row" },
        el("div", { class: "row-copy", style: "flex:1" }, secretInput),
        el("div", { class: "row-actions" }, secretSaveButton),
      ),
      secretNotice,
    ),
  );

  // ---------------------------------------------------------- studio plugin --
  //
  // The host does the resolving, the verifying and the copying; this section
  // reports what came back. Three failures read very differently and each gets
  // its own state, because collapsing them would hide the one thing the user
  // has to do next:
  //
  //   * `integrity`   — the artifact is not what its manifest describes.
  //                     Retrying installs the same wrong bytes, so the button
  //                     turns into "rebuild it" rather than "try again".
  //   * `unavailable` — there is no artifact at all. The build command is in
  //                     the host's message, and a "Choose file" affordance
  //                     appears for the case where one exists elsewhere.
  //   * everything else — reported verbatim.

  const pluginStatusLine = el("div", { class: "row-sub", text: "Checking…" });
  const pluginChip = el("span", { class: "chip chip-plain", text: "—" });
  const pluginNotice = el("div", { hidden: true });
  const pluginWarning = el("div", { hidden: true });

  const pluginRevealButton = el(
    "button",
    { class: "btn btn-sm", type: "button", on: { click: revealPluginsFolder } },
    "Open folder",
  );
  const pluginPickButton = el(
    "button",
    { class: "btn btn-sm", type: "button", hidden: true, on: { click: () => installPlugin({ pick: true }) } },
    "Choose WSync.rbxm…",
  );
  const pluginInstallButton = el(
    "button",
    { class: "btn", type: "button", on: { click: () => installPlugin() } },
    "Install plugin",
  );

  /** The last status the host gave us, or null before the first answer. */
  let plugin = null;
  /** Why there is no status, when the call itself could not be made. */
  let pluginUnreachable = null;
  let pluginBusy = false;

  const PLUGIN_SOURCE_LABEL = {
    resources: "from this app",
    env: "from WSYNC_PLUGIN_ARTIFACT",
    "dev-tree": "from the checkout",
    picked: "from the file you chose",
  };

  /** Which served project the plugin's protocol is compared against. */
  function pluginProjectId() {
    const served = api.servedProjectIds();
    if (served.length === 0) return null;
    const active = api.getState().activeProjectId;
    return served.includes(active) ? active : served[0];
  }

  function renderPlugin() {
    pluginInstallButton.disabled = pluginBusy;
    pluginPickButton.disabled = pluginBusy;
    pluginRevealButton.disabled = pluginBusy;

    if (pluginBusy) {
      pluginInstallButton.textContent = "Installing…";
    } else {
      pluginInstallButton.textContent = plugin?.installed ? "Reinstall" : "Install plugin";
    }

    if (plugin === null) {
      // Before the first answer, or after one that never arrived. The two are
      // not the same thing, and "Checking…" forever would be a lie about the
      // second.
      pluginStatusLine.textContent = pluginUnreachable ?? "Checking…";
      pluginStatusLine.title = "";
      pluginChip.textContent = "—";
      pluginChip.className = "chip chip-plain";
      pluginWarning.hidden = true;
      if (pluginUnreachable) {
        pluginInstallButton.disabled = true;
        pluginRevealButton.disabled = true;
      }
      return;
    }

    if (!plugin.pluginsDir) {
      // No Studio on this platform, so there is nothing to install into and
      // nothing to reveal. Saying so beats a button that always fails.
      pluginStatusLine.textContent = plugin.note ?? "No Roblox plugins folder on this platform";
      pluginStatusLine.title = "";
      pluginChip.textContent = "Unavailable";
      pluginChip.className = "chip chip-plain";
      pluginInstallButton.disabled = true;
      pluginRevealButton.disabled = true;
      pluginPickButton.hidden = true;
      pluginWarning.hidden = true;
      return;
    }

    if (!plugin.installed) {
      pluginStatusLine.textContent = `Not installed · ${plugin.pluginsDir}`;
      pluginStatusLine.title = plugin.pluginsDir;
      pluginChip.textContent = "Not installed";
      pluginChip.className = "chip chip-plain";
    } else {
      // Version first when it is known, because that is the question being
      // asked. The build sha and time are what actually tell two builds of the
      // same version apart — the version string alone cannot.
      const built = formatBuilt(plugin.builtAt);
      const parts = [
        plugin.pluginVersion ? `Installed ${plugin.pluginVersion}` : "Installed",
        plugin.protocolVersion === null || plugin.protocolVersion === undefined
          ? null
          : `protocol ${plugin.protocolVersion}`,
        plugin.sha256 ? `build ${plugin.sha256.slice(0, 8)}` : null,
        built ? `built ${built}` : null,
        formatBytes(plugin.size),
        plugin.modifiedAt ? `installed ${relativeTime(plugin.modifiedAt)}` : null,
      ].filter(Boolean);
      pluginStatusLine.textContent = parts.join(" · ");
      pluginStatusLine.title = plugin.path ?? "";
      pluginChip.textContent = plugin.verified ? "Verified" : "Unverified";
      pluginChip.className = `chip ${plugin.verified ? "chip-ok" : "chip-warn"}`;
    }

    // The protocol mismatch is the failure that looks like nothing happening:
    // Studio connects, the daemon rejects the hello, and the user sees a dead
    // panel. It gets its own line rather than sharing the note.
    if (plugin.warning) showNotice(pluginWarning, "danger", plugin.warning);
    else pluginWarning.hidden = true;

    // A note on a *status* explains a degraded answer — an unmatched file, a
    // stale single-file plugin still in the folder. Worth showing unprompted,
    // but never over the top of a fresh install result.
    if (plugin.note && !pluginBusy && pluginNotice.hidden) {
      showNotice(pluginNotice, "warn", plugin.note);
    }
  }

  async function refreshPluginStatus() {
    try {
      plugin = await api.host.pluginStatus(pluginProjectId());
      pluginUnreachable = null;
    } catch (error) {
      plugin = null;
      // `plugin_status` is written not to throw, so anything landing here is
      // the boundary itself failing — no host at all, or an IPC error. Either
      // way the section has nothing true to report and says so, once.
      pluginUnreachable = error?.isHostless
        ? "Needs the WSync desktop host"
        : (error?.message ?? String(error));
    }
    renderPlugin();
  }

  async function installPlugin(options) {
    pluginBusy = true;
    pluginNotice.hidden = true;
    renderPlugin();
    try {
      const report = await api.host.pluginInstall(options);
      pluginPickButton.hidden = true;
      const where = PLUGIN_SOURCE_LABEL[report.source] ?? report.source;
      const builtAt = formatBuilt(report.builtAt);
      const details = [
        report.protocolVersion === null || report.protocolVersion === undefined
          ? null
          : `protocol ${report.protocolVersion}`,
        report.sha256 ? `build ${report.sha256.slice(0, 8)}` : null,
        builtAt ? `built ${builtAt}` : null,
      ].filter(Boolean);
      const identity = `${report.pluginVersion ? `WSync ${report.pluginVersion}` : "the plugin"}${
        details.length ? ` (${details.join(", ")})` : ""
      }`;
      showNotice(
        pluginNotice,
        report.verified ? "ok" : "warn",
        `Installed ${identity} ${where} to ${report.path}. Studio reloads local plugins on its own — restart Studio only if it still shows the old build.${
          report.note ? ` ${report.note}` : ""
        }`,
      );
      api.setStatus(
        report.pluginVersion ? `Studio plugin ${report.pluginVersion} installed.` : "Studio plugin installed.",
        report.verified ? "ok" : "warn",
      );
    } catch (error) {
      reportPluginError(error);
    } finally {
      // Clearing busy *before* the refresh, so the one `renderPlugin` it does
      // draws the settled state rather than a second "Installing…" frame. The
      // notice set above survives it — `renderPlugin` only fills an empty one.
      pluginBusy = false;
      await refreshPluginStatus();
    }
  }

  function reportPluginError(error) {
    if (error?.isCancelled) return;
    if (error?.isHostless) {
      showNotice(
        pluginNotice,
        "warn",
        "Installing the Studio plugin needs the WSync desktop host; it cannot run in a browser preview.",
      );
      return;
    }
    if (error?.isIntegrity) {
      // Nothing was written. Retrying would install the same wrong bytes, so
      // the only honest next step is a rebuild.
      showNotice(pluginNotice, "danger", error.message);
      return;
    }
    if (error?.isUnavailable) {
      // The host's message already carries `node plugin/scripts/build.mjs`.
      showNotice(pluginNotice, "warn", error.message);
      // Offering to pick a file only makes sense where there is somewhere to
      // install it: `unavailable` also covers "this platform has no Roblox
      // plugins folder", and the status line is what knows which it was.
      pluginPickButton.hidden = !plugin?.pluginsDir;
      return;
    }
    showNotice(pluginNotice, error?.isNotImplemented ? "warn" : "danger", error?.message ?? String(error));
  }

  async function revealPluginsFolder() {
    try {
      await api.host.pluginsDirReveal();
    } catch (error) {
      showNotice(pluginNotice, error?.isHostless ? "warn" : "danger", error?.message ?? String(error));
    }
  }

  renderPlugin();
  void refreshPluginStatus();

  layout.append(
    section(
      "Studio plugin",
      "Installs WSync.rbxm into the Roblox plugins folder, after checking it against the sha256 its build published. A plugin whose protocol does not match the running daemon is flagged here.",
      el(
        "div",
        { class: "row" },
        el(
          "div",
          { class: "row-copy" },
          el("div", { class: "row-title", text: "Plugin status" }),
          pluginStatusLine,
        ),
        el("div", { class: "row-actions" }, pluginChip, pluginRevealButton, pluginPickButton, pluginInstallButton),
      ),
      pluginWarning,
      pluginNotice,
    ),
  );

  // -------------------------------------------------------- served projects --

  const servedBody = el("div", {});

  function renderServed() {
    const served = api.servedProjectIds();
    if (served.length === 0) {
      servedBody.replaceChildren(
        el("p", {
          class: "field-hint",
          text: "No project is being served. Turn a project on from the Projects view.",
        }),
      );
      return;
    }
    servedBody.replaceChildren(
      ...served.map((id) => {
        const project = api.getProject(id);
        const session = api.getDaemonSession(id);
        const link = api.getLinkState();
        const where = session?.ok
          ? `port ${session.port} · pid ${session.pid}${session.managed === false ? " · owned elsewhere" : ""}`
          : "not running";
        return el(
          "div",
          { class: "row" },
          el(
            "div",
            { class: "row-copy" },
            el("div", { class: "row-title", text: project?.name ?? id }),
            el("div", { class: "row-sub", text: where }),
          ),
          el(
            "div",
            { class: "row-actions" },
            link?.projectId === id
              ? el("span", { class: "chip chip-plain", text: link.state })
              : null,
            el(
              "button",
              {
                class: "btn btn-sm",
                type: "button",
                on: {
                  click: async (event) => {
                    event.target.disabled = true;
                    await api.stopProject(id);
                    renderServed();
                  },
                },
              },
              "Stop",
            ),
          ),
        );
      }),
    );
  }

  renderServed();
  layout.append(section("Served projects", "One daemon per project, loopback only.", servedBody));

  // -------------------------------------------------------- engine defaults --

  layout.append(
    section(
      "Sync engine defaults",
      "Workspace-level defaults written to ~/.wsync/config.toml. The editor arrives with the engine's config surface.",
      el("p", { class: "field-hint", text: "Not editable yet." }),
    ),
  );

  // ------------------------------------------------------------- developer --

  layout.append(
    section(
      "Developer",
      "Layout affordances for work in progress. These render fixtures; they never touch a project.",
      el(
        "div",
        { class: "row" },
        el(
          "div",
          { class: "row-copy" },
          el("div", { class: "row-title", text: "Backlog window" }),
          el("div", { class: "row-sub", text: "Opens the backlog window for the served project." }),
        ),
        el(
          "div",
          { class: "row-actions" },
          el(
            "button",
            { class: "btn", type: "button", on: { click: () => api.openBacklog({}) } },
            "Preview",
          ),
        ),
      ),
    ),
  );

  // ------------------------------------------------------------------ about --
  //
  // Two builds are in play at once and they are versioned separately: this
  // app, and the engine binary serving a project. A bug report that names only
  // one of them is half a bug report, so the daemon's own identity — the
  // `version`, `commit`, `dirty` and `protocol` from its `/hello` — is shown
  // beside the app's and can be copied in one click.

  const info = api.appInfo();

  const daemonIdentity = el("span", { class: "about-daemon-text mono", text: "—" });
  const daemonCopyButton = el(
    "button",
    { class: "btn btn-sm", type: "button", hidden: true, on: { click: copyDaemonIdentity } },
    "Copy",
  );
  /** The exact string the copy button puts on the clipboard, or null. */
  let daemonIdentityText = null;

  function renderDaemonIdentity(status) {
    // `/hello` is the daemon's own answer; the host passes it through
    // untouched on `daemonStatus`, so nothing here is second-hand.
    const hello = status?.hello ?? null;
    if (!hello) {
      daemonIdentityText = null;
      // The first line only: an unreachable daemon's `detail` carries its
      // stderr tail, which belongs in the Projects view's diagnostic, not in a
      // one-line About row. The whole thing stays reachable as the tooltip.
      const detail = String(status?.detail ?? "").split("\n")[0];
      daemonIdentity.textContent = status
        ? detail || "not answering"
        : "no project is being served";
      daemonIdentity.title = status?.detail ?? "";
      daemonIdentity.classList.remove("mono");
      daemonCopyButton.hidden = true;
      return;
    }

    daemonIdentityText = [
      `daemon ${hello.version ?? "?"}`,
      hello.protocol === undefined || hello.protocol === null ? null : `protocol ${hello.protocol}`,
      hello.commit ?? null,
      hello.dirty === true ? "dirty" : null,
    ]
      .filter(Boolean)
      .join(" · ");
    daemonIdentity.textContent = daemonIdentityText;
    daemonIdentity.classList.add("mono");
    daemonIdentity.title = hello.writesLog ? `writes log: ${hello.writesLog}` : "";
    daemonCopyButton.hidden = false;
  }

  async function copyDaemonIdentity() {
    if (!daemonIdentityText) return;
    const copied = await copyText(daemonIdentityText);
    api.setStatus(copied ? "Daemon build copied." : "Could not copy to the clipboard.", copied ? "ok" : "warn");
  }

  /** Re-read `/hello` through the same status path the Projects view polls. */
  async function refreshDaemonIdentity() {
    const projectId = pluginProjectId();
    if (!projectId) {
      renderDaemonIdentity(null);
      return;
    }
    renderDaemonIdentity(await api.daemonStatus(projectId));
  }

  renderDaemonIdentity(null);
  void refreshDaemonIdentity();

  layout.append(
    section(
      "About",
      null,
      el(
        "div",
        { class: "kv" },
        el("span", { class: "kv-key", text: "Version" }),
        el("span", { class: "kv-value", text: info?.version ?? "—" }),
        el("span", { class: "kv-key", text: "Protocol" }),
        el("span", { class: "kv-value", text: info?.protocol ?? "—" }),
        el("span", { class: "kv-key", text: "Daemon" }),
        el("span", { class: "kv-value about-daemon" }, daemonIdentity, daemonCopyButton),
        el("span", { class: "kv-key", text: "Platform" }),
        el("span", { class: "kv-value", text: info ? `${info.platform} · ${info.target}` : "browser preview" }),
        el("span", { class: "kv-key", text: "Updates" }),
        el("span", {
          class: "kv-value",
          text: info?.updaterConfigured
            ? "Signed updates enabled"
            : "Not configured — this build has no updater key",
        }),
        el("span", { class: "kv-key", text: "Data" }),
        el("span", { class: "kv-value path", text: info?.dataDir ?? "—", title: info?.dataDir ?? "" }),
        el("span", { class: "kv-key", text: "State" }),
        el("span", {
          class: "kv-value path",
          text: api.persistence() === "host" ? (info?.stateFile ?? "—") : "in memory only",
          title: info?.stateFile ?? "",
        }),
        el("span", { class: "kv-key", text: "Registry" }),
        el("span", { class: "kv-value kv-value-muted", text: plural(api.projects().length, "project") }),
      ),
    ),
  );

  // ------------------------------------------------------------- lifecycle --

  const unsubscribers = [
    api.onBus("state", (changed) => {
      if ("servedProjectIds" in changed || "daemonSessions" in changed) {
        renderServed();
        // Both the plugin's protocol check and the About line read a *served*
        // daemon, so which project is served is exactly what changes them.
        void refreshPluginStatus();
        void refreshDaemonIdentity();
      }
      if ("appearanceTheme" in changed) renderThemes();
    }),
    // The broker can come up or go down without this view touching it: at boot
    // for a folder authorized in an earlier run, or when it loses its port.
    api.onBus("broker", () => renderProjectsRoot()),
    // A daemon coming up or going down is what makes the protocol comparison
    // possible or impossible; neither passes through `state`.
    api.onBus("daemon", () => {
      void refreshPluginStatus();
      void refreshDaemonIdentity();
    }),
  ];

  api.setStatus("Settings changes apply immediately.");

  return () => {
    for (const unsubscribe of unsubscribers) unsubscribe();
  };
}

function section(title, sub, ...children) {
  return el(
    "section",
    { class: "section" },
    el(
      "div",
      { class: "section-head" },
      el(
        "div",
        {},
        el("h2", { class: "section-title", text: title }),
        sub ? el("p", { class: "section-sub", text: sub }) : null,
      ),
    ),
    el("div", { class: "section-body" }, ...children),
  );
}

function showNotice(node, tone, message) {
  node.hidden = false;
  node.className = `notice notice-${tone === "ok" ? "accent" : tone}`;
  // `notice-text` keeps the host's line breaks. Several of these messages are
  // instructions — "build it:\n  node plugin/scripts/build.mjs" — and a command
  // reflowed into the middle of a paragraph is a command nobody spots.
  node.replaceChildren(icon("alert", 14), el("span", { class: "notice-text", text: message }));
}

/** "Aug 10, 4:14 AM" from the manifest's ISO `builtAt`; null when absent or unparsable. */
function formatBuilt(iso) {
  if (typeof iso !== "string" || iso === "") return null;
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return null;
  return date.toLocaleString([], { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
}

/** A plugin artifact's size, at the precision anyone actually reads it at. */
function formatBytes(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes)) return null;
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/**
 * Put text on the clipboard, with a fallback.
 *
 * `navigator.clipboard` needs a secure context, and the macOS webview serves
 * the app from a custom scheme that does not always qualify. The hidden
 * textarea is the path that works there, so both exist rather than a copy
 * button that silently does nothing on one platform.
 */
async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Fall through.
  }
  try {
    const field = el("textarea", { value: text, "aria-hidden": "true" });
    field.style.cssText = "position:fixed;top:-1000px;opacity:0";
    document.body.append(field);
    field.select();
    const copied = document.execCommand("copy");
    field.remove();
    return copied;
  } catch {
    return false;
  }
}
