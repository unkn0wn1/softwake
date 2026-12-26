const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

const statePill = document.getElementById("state-pill");
const phasePill = document.getElementById("phase-pill");
const backendValue = document.getElementById("backend-value");
const captureValue = document.getElementById("capture-value");
const muteValue = document.getElementById("mute-value");
const soulValue = document.getElementById("soul-value");
const setupValue = document.getElementById("setup-value");
const detailValue = document.getElementById("detail-value");
const errorBanner = document.getElementById("error-banner");
const buildStamp = document.getElementById("build-stamp");

const btnWake = document.getElementById("btn-wake");
const btnSleep = document.getElementById("btn-sleep");
const btnHibernate = document.getElementById("btn-hibernate");
const btnResume = document.getElementById("btn-resume");
const btnMute = document.getElementById("btn-mute");

const soulDirValue = document.getElementById("soul-dir-value");
const soulOk = document.getElementById("soul-ok");
const soulError = document.getElementById("soul-error");
const btnOpenSoulFolder = document.getElementById("btn-open-soul-folder");
const btnReloadSoul = document.getElementById("btn-reload-soul");

const btnHudMini = document.getElementById("btn-hud-mini");
const btnHudFull = document.getElementById("btn-hud-full");
const btnHudHide = document.getElementById("btn-hud-hide");

const backendSelect = document.getElementById("backend-select");
const xaiVoiceSelect = document.getElementById("xai-voice-select");
const btnApplyBackend = document.getElementById("btn-apply-backend");

const bargeInEnabled = document.getElementById("barge-in-enabled");
const bargeInRmsRow = document.getElementById("barge-in-rms-row");
const bargeInRms = document.getElementById("barge-in-rms");
const bargeInRmsVal = document.getElementById("barge-in-rms-val");
const bargeInMsRow = document.getElementById("barge-in-ms-row");
const bargeInMs = document.getElementById("barge-in-ms");
const bargeInMsVal = document.getElementById("barge-in-ms-val");
const bargeInThresholdRow = document.getElementById("barge-in-threshold-row");
const bargeInThreshold = document.getElementById("barge-in-threshold");
const bargeInThresholdVal = document.getElementById("barge-in-threshold-val");
const bargeInOk = document.getElementById("barge-in-ok");
const bargeInError = document.getElementById("barge-in-error");
const btnApplyBargeIn = document.getElementById("btn-apply-barge-in");
const btnResetBargeIn = document.getElementById("btn-reset-barge-in");

const phrasesWake = document.getElementById("phrases-wake");
const phrasesSleep = document.getElementById("phrases-sleep");
const phrasesHibernate = document.getElementById("phrases-hibernate");
const phrasesOk = document.getElementById("phrases-ok");
const phrasesError = document.getElementById("phrases-error");
const btnApplyPhrases = document.getElementById("btn-apply-phrases");
const btnResetPhrases = document.getElementById("btn-reset-phrases");

const cardShell = document.getElementById("card-shell");
const toolsEnabled = document.getElementById("tools-enabled");
const toolsConfirmTimeout = document.getElementById("tools-confirm-timeout");
const toolsConfirmTimeoutVal = document.getElementById("tools-confirm-timeout-val");
const toolsAllowAll = document.getElementById("tools-allow-all");
const toolsPolicyList = document.getElementById("tools-policy-list");
const toolsScreenCapture = document.getElementById("tools-screen-capture");
const toolsVisionProvider = document.getElementById("tools-vision-provider");
const toolsVisionXaiFields = document.getElementById("tools-vision-xai-fields");
const toolsVisionXaiModel = document.getElementById("tools-vision-xai-model");
const toolsVisionGeminiFields = document.getElementById("tools-vision-gemini-fields");
const toolsVisionGeminiModel = document.getElementById("tools-vision-gemini-model");
const toolsVisionGeminiStatus = document.getElementById("tools-vision-gemini-status");
const toolsVisionLocalFields = document.getElementById("tools-vision-local-fields");
const toolsVisionLocalEndpoint = document.getElementById("tools-vision-local-endpoint");
const toolsVisionLocalModel = document.getElementById("tools-vision-local-model");
const toolsOrcaEnabled = document.getElementById("tools-orca-enabled");
const toolsOrcaEnv = document.getElementById("tools-orca-env");
const toolsMcpList = document.getElementById("tools-mcp-list");
const toolsShellEnabled = document.getElementById("tools-shell-enabled");
const btnShellModeAsk = document.getElementById("btn-shell-mode-ask");
const btnShellModeTaint = document.getElementById("btn-shell-mode-taint");
const btnShellModeFull = document.getElementById("btn-shell-mode-full");
const toolsShellModeDesc = document.getElementById("tools-shell-mode-desc");
const toolsResetYoloRow = document.getElementById("tools-reset-yolo-row");
const toolsResetYoloOnSleep = document.getElementById("tools-reset-yolo-on-sleep");
const toolsShellTimeoutRow = document.getElementById("tools-shell-timeout-row");
const toolsShellTimeout = document.getElementById("tools-shell-timeout");
const toolsOk = document.getElementById("tools-ok");
const toolsError = document.getElementById("tools-error");
const btnToolsApply = document.getElementById("btn-tools-apply");
const btnToolsReset = document.getElementById("btn-tools-reset");
const yoloConfirmDialog = document.getElementById("yolo-confirm-dialog");
const btnYoloConfirmCancel = document.getElementById("btn-yolo-confirm-cancel");
const btnYoloConfirmArm = document.getElementById("btn-yolo-confirm-arm");

const xaiAuthBadge = document.getElementById("xai-auth-badge");
const xaiAuthDetail = document.getElementById("xai-auth-detail");
const xaiOauthBox = document.getElementById("xai-oauth-box");
const xaiUserCode = document.getElementById("xai-user-code");
const btnOpenXaiUrl = document.getElementById("btn-open-xai-url");
const xaiOauthStatus = document.getElementById("xai-oauth-status");
const btnXaiSignin = document.getElementById("btn-xai-signin");
const btnXaiSignout = document.getElementById("btn-xai-signout");

const DEFAULT_BARGE_IN = {
  enabled: true,
  hold_ms: 200,
  min_rms: 0.015,
  vad_threshold: 0.65,
};

const DEFAULT_PHRASES = {
  wake: ["hey softwake"],
  sleep: ["softwake sleep", "go to sleep"],
  hibernate: ["softwake hibernate"],
};

const BUILTIN_TOOL_POLICIES = [
  { name: "open_url", defaultTier: "confirm_required" },
  { name: "launch_app", defaultTier: "confirm_required" },
  { name: "clipboard_read", defaultTier: "read_only" },
  { name: "clipboard_write", defaultTier: "confirm_required" },
  { name: "media_control", defaultTier: "read_only" },
  { name: "capture_screen", defaultTier: "confirm_required" },
  { name: "orca_status", defaultTier: "read_only" },
  { name: "orca_send_message", defaultTier: "confirm_required" },
];

const SHELL_MODE_DESCRIPTIONS = {
  ask: "Always ask before running any command.",
  taint_aware_yolo:
    "Runs commands on clean sessions. Once external data (screen, clipboard, inbox, MCP, or shell output) is read, asks first until Softwake sleeps.",
  full_yolo:
    "Commands run straight away. Anything you can do in a terminal, it can do.",
};

const DEFAULT_TOOLS = {
  enabled: true,
  confirm_timeout_secs: 20,
  screen_capture_enabled: false,
  vision_provider: "auto",
  vision_xai_model: "grok-2-vision-1212",
  vision_gemini_model: "gemini-4-neon",
  vision_local_endpoint: null,
  vision_local_model: null,
  orca_enabled: true,
  orca_environment: null,
  per_tool_overrides: {},
  allow_all_standard_tools: false,
  shell_enabled: false,
  shell_mode: "ask",
  reset_yolo_on_sleep: true,
  shell_timeout_secs: 30,
};

let lastStatus = null;
let backendDirty = false;
let bargeInDirty = false;
let phrasesDirty = false;
let toolsDirty = false;
let currentMcpServers = [];
let currentPerToolOverrides = {};
let currentGeminiConfigured = false;
const dirtyOverrideTools = new Set();
let selectedShellMode = "ask";
let persistedShellMode = "ask";
let currentAecDelayMs = null;
let currentVerificationUrl = null;
let oauthPollTimer = null;
const inlineTimers = new Map();

function setError(message) {
  if (!message) {
    errorBanner.hidden = true;
    errorBanner.textContent = "";
    return;
  }
  errorBanner.hidden = false;
  errorBanner.textContent = String(message);
}

function clearInlineTimer(key) {
  const existing = inlineTimers.get(key);
  if (existing !== undefined) {
    clearTimeout(existing);
    inlineTimers.delete(key);
  }
}

function showInlineOk(okEl, errEl, key, message) {
  clearInlineTimer(key);
  errEl.hidden = true;
  errEl.textContent = "";
  okEl.textContent = String(message);
  okEl.hidden = false;
  const timer = setTimeout(() => {
    okEl.hidden = true;
    okEl.textContent = "";
    inlineTimers.delete(key);
  }, 3200);
  inlineTimers.set(key, timer);
}

function showInlineError(okEl, errEl, key, message) {
  clearInlineTimer(key);
  okEl.hidden = true;
  okEl.textContent = "";
  errEl.textContent = String(message);
  errEl.hidden = false;
}

function clearInlineFeedback(okEl, errEl, key) {
  clearInlineTimer(key);
  okEl.hidden = true;
  okEl.textContent = "";
  errEl.hidden = true;
  errEl.textContent = "";
}

function syncSoulDir(dir) {
  if (typeof dir === "string" && dir.trim().length > 0) {
    const trimmed = dir.trim();
    soulDirValue.textContent = trimmed;
    soulDirValue.title = trimmed;
  }
}

function updateBargeInReadouts() {
  bargeInRmsVal.textContent = Number(bargeInRms.value).toFixed(3);
  bargeInMsVal.textContent = `${Math.round(Number(bargeInMs.value))} ms`;
  bargeInThresholdVal.textContent = Number(bargeInThreshold.value).toFixed(2);
  const disabled = !bargeInEnabled.checked;
  bargeInRms.disabled = disabled;
  bargeInMs.disabled = disabled;
  bargeInThreshold.disabled = disabled;
  bargeInRmsRow.classList.toggle("is-disabled", disabled);
  bargeInMsRow.classList.toggle("is-disabled", disabled);
  bargeInThresholdRow.classList.toggle("is-disabled", disabled);
}

function applyBargeInToInputs(bargeIn) {
  bargeInEnabled.checked = Boolean(bargeIn.enabled);
  bargeInRms.value = String(
    typeof bargeIn.min_rms === "number" ? bargeIn.min_rms : DEFAULT_BARGE_IN.min_rms,
  );
  bargeInMs.value = String(
    typeof bargeIn.hold_ms === "number" ? bargeIn.hold_ms : DEFAULT_BARGE_IN.hold_ms,
  );
  bargeInThreshold.value = String(
    typeof bargeIn.vad_threshold === "number"
      ? bargeIn.vad_threshold
      : DEFAULT_BARGE_IN.vad_threshold,
  );
  updateBargeInReadouts();
}

function syncBargeInFromDaemon(bargeIn) {
  if (!bargeIn) return;
  currentAecDelayMs =
    typeof bargeIn.aec_delay_ms === "number" ? bargeIn.aec_delay_ms : null;
  if (bargeInDirty) return;
  applyBargeInToInputs(bargeIn);
}

function applyPhrasesToInputs(phrases) {
  phrasesWake.value = Array.isArray(phrases.wake) ? phrases.wake.join("\n") : "";
  phrasesSleep.value = Array.isArray(phrases.sleep) ? phrases.sleep.join("\n") : "";
  phrasesHibernate.value = Array.isArray(phrases.hibernate)
    ? phrases.hibernate.join("\n")
    : "";
}

function syncPhrasesFromDaemon(phrases) {
  if (!phrases || phrasesDirty) return;
  applyPhrasesToInputs(phrases);
}

function parsePhraseLines(raw) {
  return String(raw || "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

function normalizeShellMode(value) {
  if (value === "taint_aware_yolo" || value === "full_yolo") {
    return value;
  }
  return "ask";
}

function effectivePolicyValueForTool(toolName, defaultTier) {
  const overrideVal = currentPerToolOverrides[toolName];
  if (
    overrideVal === "confirm_required" ||
    overrideVal === "read_only" ||
    overrideVal === "disabled"
  ) {
    return overrideVal;
  }
  if (toolsAllowAll.checked) {
    return "read_only";
  }
  return defaultTier;
}

function renderPerToolPolicyRows() {
  toolsPolicyList.textContent = "";
  const seen = new Set();
  const rows = [];

  for (const item of BUILTIN_TOOL_POLICIES) {
    seen.add(item.name);
    rows.push({ name: item.name, defaultTier: item.defaultTier });
  }

  const extraKeys = Object.keys(currentPerToolOverrides)
    .filter((key) => key !== "run_shell" && !seen.has(key) && key.startsWith("mcp__"))
    .sort();
  for (const key of extraKeys) {
    rows.push({ name: key, defaultTier: "confirm_required" });
  }

  for (const item of rows) {
    const row = document.createElement("div");
    row.className = "tool-policy-row";

    const label = document.createElement("span");
    label.className = "tool-policy-name";
    label.textContent = item.name;
    label.title = item.name;

    const seg = document.createElement("div");
    seg.className = "tool-policy-seg";
    seg.setAttribute("role", "group");
    seg.setAttribute("aria-label", `Policy for ${item.name}`);

    const activeValue = effectivePolicyValueForTool(item.name, item.defaultTier);
    const choices = [
      { value: "confirm_required", text: "Ask", activeClass: "is-active-ask" },
      { value: "read_only", text: "Always", activeClass: "is-active-always" },
      { value: "disabled", text: "Off", activeClass: "is-active-off" },
    ];

    for (const choice of choices) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.textContent = choice.text;
      const isActive = activeValue === choice.value;
      if (isActive) {
        btn.className = choice.activeClass;
      }
      btn.setAttribute("aria-pressed", String(isActive));
      btn.addEventListener("click", () => {
        currentPerToolOverrides[item.name] = choice.value;
        dirtyOverrideTools.add(item.name);
        markToolsDirty();
      });
      seg.appendChild(btn);
    }

    row.appendChild(label);
    row.appendChild(seg);
    toolsPolicyList.appendChild(row);
  }
}

function updateShellModeControls() {
  const shellOn = toolsShellEnabled.checked;
  const activeMode = shellOn ? selectedShellMode : "ask";

  const buttons = [
    { el: btnShellModeAsk, mode: "ask", activeClass: "is-active-ask" },
    { el: btnShellModeTaint, mode: "taint_aware_yolo", activeClass: "is-active-taint" },
    { el: btnShellModeFull, mode: "full_yolo", activeClass: "is-active-full" },
  ];

  for (const item of buttons) {
    item.el.disabled = !shellOn;
    item.el.classList.remove("is-active-ask", "is-active-taint", "is-active-full");
    const isActive = activeMode === item.mode;
    if (isActive) {
      item.el.classList.add(item.activeClass);
    }
    item.el.setAttribute("aria-pressed", String(isActive));
  }

  toolsShellModeDesc.textContent =
    SHELL_MODE_DESCRIPTIONS[activeMode] || SHELL_MODE_DESCRIPTIONS.ask;
  toolsResetYoloOnSleep.disabled = !shellOn;
  toolsResetYoloRow.classList.toggle("is-disabled", !shellOn);
  toolsShellTimeout.disabled = !shellOn;
  toolsShellTimeoutRow.classList.toggle("is-disabled", !shellOn);
}

function updateGeminiStatusHint(configured) {
  if (typeof configured === "boolean") {
    currentGeminiConfigured = configured;
  }
  toolsVisionGeminiStatus.textContent = currentGeminiConfigured
    ? "GEMINI_API_KEY detected"
    : "Set GEMINI_API_KEY in your environment";
}

function updateToolsUiState() {
  const secs = Math.round(Number(toolsConfirmTimeout.value) || DEFAULT_TOOLS.confirm_timeout_secs);
  toolsConfirmTimeoutVal.textContent = `${secs} s`;
  const provider = toolsVisionProvider.value || "auto";
  toolsVisionXaiFields.hidden = !(provider === "auto" || provider === "xai");
  toolsVisionGeminiFields.hidden = !(provider === "auto" || provider === "gemini");
  toolsVisionLocalFields.hidden = !(provider === "auto" || provider === "local");
  renderPerToolPolicyRows();
  updateShellModeControls();
}

function renderMcpServersList() {
  toolsMcpList.textContent = "";
  if (!Array.isArray(currentMcpServers) || currentMcpServers.length === 0) {
    const empty = document.createElement("p");
    empty.className = "hint";
    empty.textContent =
      "No external MCP servers configured yet. Add entries under tools.mcp_servers in config.json.";
    toolsMcpList.appendChild(empty);
    return;
  }

  for (const srv of currentMcpServers) {
    const row = document.createElement("div");
    row.className = "mcp-item";

    const left = document.createElement("label");
    left.className = "mcp-item-left";

    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.checked = Boolean(srv.enabled);
    checkbox.addEventListener("change", () => {
      srv.enabled = checkbox.checked;
      markToolsDirty();
    });

    const idSpan = document.createElement("span");
    idSpan.className = "mcp-id";
    idSpan.textContent = srv.id || "unnamed";
    idSpan.title = srv.id || "unnamed";

    left.appendChild(checkbox);
    left.appendChild(idSpan);

    const badges = document.createElement("div");
    badges.className = "mcp-badges";

    const transportBadge = document.createElement("span");
    transportBadge.className = "mcp-pill mcp-transport";
    transportBadge.textContent = srv.transport === "http" ? "http" : "stdio";

    const tierBadge = document.createElement("span");
    const isReadOnly = srv.default_tier === "read_only";
    tierBadge.className = `mcp-pill ${isReadOnly ? "mcp-tier-read" : "mcp-tier-confirm"}`;
    tierBadge.textContent = isReadOnly ? "Tier 1 Read" : "Tier 2 Confirm";

    badges.appendChild(transportBadge);
    badges.appendChild(tierBadge);

    row.appendChild(left);
    row.appendChild(badges);
    toolsMcpList.appendChild(row);
  }
}

function applyToolsToInputs(tools) {
  toolsEnabled.checked = Boolean(tools.enabled);
  const timeout =
    typeof tools.confirm_timeout_secs === "number"
      ? tools.confirm_timeout_secs
      : DEFAULT_TOOLS.confirm_timeout_secs;
  toolsConfirmTimeout.value = String(Math.max(5, Math.min(120, Math.round(timeout))));
  toolsAllowAll.checked = Boolean(tools.allow_all_standard_tools);

  const nextOverrides = {};
  if (tools.per_tool_overrides && typeof tools.per_tool_overrides === "object") {
    for (const [key, val] of Object.entries(tools.per_tool_overrides)) {
      if (key === "run_shell" && val === "read_only") continue;
      if (val === "read_only" || val === "confirm_required" || val === "disabled") {
        nextOverrides[key] = val;
      }
    }
  }
  currentPerToolOverrides = nextOverrides;

  toolsScreenCapture.checked = Boolean(tools.screen_capture_enabled);

  const provider = ["auto", "xai", "gemini", "local"].includes(tools.vision_provider)
    ? tools.vision_provider
    : DEFAULT_TOOLS.vision_provider;
  toolsVisionProvider.value = provider;
  toolsVisionXaiModel.value =
    typeof tools.vision_xai_model === "string" && tools.vision_xai_model.trim().length > 0
      ? tools.vision_xai_model
      : DEFAULT_TOOLS.vision_xai_model;
  toolsVisionGeminiModel.value =
    typeof tools.vision_gemini_model === "string" &&
    tools.vision_gemini_model.trim().length > 0
      ? tools.vision_gemini_model
      : DEFAULT_TOOLS.vision_gemini_model;
  updateGeminiStatusHint(tools.vision_gemini_configured);
  toolsVisionLocalEndpoint.value =
    typeof tools.vision_local_endpoint === "string" ? tools.vision_local_endpoint : "";
  toolsVisionLocalModel.value =
    typeof tools.vision_local_model === "string" ? tools.vision_local_model : "";

  toolsOrcaEnabled.checked = Boolean(tools.orca_enabled);
  toolsOrcaEnv.value =
    typeof tools.orca_environment === "string" ? tools.orca_environment : "";

  toolsShellEnabled.checked = Boolean(tools.shell_enabled);
  selectedShellMode = toolsShellEnabled.checked
    ? normalizeShellMode(tools.shell_mode)
    : "ask";
  toolsResetYoloOnSleep.checked =
    typeof tools.reset_yolo_on_sleep === "boolean"
      ? tools.reset_yolo_on_sleep
      : DEFAULT_TOOLS.reset_yolo_on_sleep;
  const shellTimeout =
    typeof tools.shell_timeout_secs === "number"
      ? tools.shell_timeout_secs
      : DEFAULT_TOOLS.shell_timeout_secs;
  toolsShellTimeout.value = String(Math.max(1, Math.min(300, Math.round(shellTimeout))));

  if (Array.isArray(tools.mcp_servers)) {
    currentMcpServers = tools.mcp_servers.map((srv) => ({
      id: String(srv.id || ""),
      enabled: Boolean(srv.enabled),
      transport: srv.transport === "http" ? "http" : "stdio",
      default_tier:
        srv.default_tier === "read_only" ? "read_only" : "confirm_required",
    }));
  }
  renderMcpServersList();
  updateToolsUiState();
}

function syncToolsFromDaemon(tools) {
  if (!tools) return;
  if (typeof tools.vision_gemini_configured === "boolean") {
    updateGeminiStatusHint(tools.vision_gemini_configured);
  }
  persistedShellMode = tools.shell_enabled
    ? normalizeShellMode(tools.shell_mode)
    : "ask";
  if (!toolsDirty) {
    dirtyOverrideTools.clear();
    applyToolsToInputs(tools);
    return;
  }
  if (tools.per_tool_overrides && typeof tools.per_tool_overrides === "object") {
    let merged = false;
    for (const [key, val] of Object.entries(tools.per_tool_overrides)) {
      if (dirtyOverrideTools.has(key)) continue;
      if (key === "run_shell" && val === "read_only") continue;
      if (val === "read_only" || val === "confirm_required" || val === "disabled") {
        if (currentPerToolOverrides[key] !== val) {
          currentPerToolOverrides[key] = val;
          merged = true;
        }
      }
    }
    if (merged) {
      renderPerToolPolicyRows();
    }
  }
}

function renderPhase(phase) {
  const value = phase || "idle";
  phasePill.textContent = value;
  phasePill.className = `pill pill-${value}`;
}

function renderHudModeButtons(mode) {
  btnHudMini.classList.toggle("is-active", mode === "mini");
  btnHudFull.classList.toggle("is-active", mode === "full");
}

function renderStatus(status) {
  if (!status) return;
  lastStatus = status;
  statePill.textContent = status.state;
  statePill.className = `pill pill-${status.state}`;
  renderPhase(status.turn_phase);

  const backend = status.backend || "local";
  const voice = status.xai_voice || "eve";
  backendValue.textContent =
    backend === "xai-s2s" ? `xai-s2s (${voice})` : "local";

  if (!backendDirty) {
    backendSelect.value = backend === "xai-s2s" ? "xai-s2s" : "local";
    if (["eve", "ara", "rex", "sal", "leo"].includes(voice)) {
      xaiVoiceSelect.value = voice;
    }
  }

  captureValue.textContent = status.capture_running ? "running" : "stopped";
  muteValue.textContent = status.mic_muted ? "muted" : "active";
  if (status.soul) {
    soulValue.textContent = status.soul.ok
      ? status.soul_reload_pending
        ? "valid (reload pending)"
        : "valid"
      : `invalid: ${status.soul.reason || "check soul files"}`;
  } else {
    soulValue.textContent = "unknown";
  }
  detailValue.textContent = status.detail || "—";

  btnWake.disabled = status.state !== "sleep";
  btnSleep.disabled = status.state !== "awake";
  btnHibernate.disabled = status.state === "hibernate";
  btnResume.disabled = status.state !== "hibernate";
  btnMute.textContent = status.mic_muted ? "Unmute Mic" : "Mute Mic";

  if (status.soul_dir) {
    syncSoulDir(status.soul_dir);
  }
  if (status.barge_in) {
    syncBargeInFromDaemon(status.barge_in);
  }
  if (status.phrases) {
    syncPhrasesFromDaemon(status.phrases);
  }
  if (status.tools) {
    syncToolsFromDaemon(status.tools);
  }
}

function renderSetup(setup) {
  if (!setup) return;
  if (setup.soul_dir) {
    syncSoulDir(setup.soul_dir);
  }
  if (setup.ready) {
    setupValue.textContent = "ready";
  } else if (Array.isArray(setup.missing_models) && setup.missing_models.length > 0) {
    setupValue.textContent = `missing: ${setup.missing_models.join(", ")}`;
  } else {
    setupValue.textContent = "incomplete (run softwaked setup)";
  }
}

function renderXaiAuth(auth) {
  if (!auth) return;
  if (auth.source === "oauth") {
    xaiAuthBadge.textContent = "Signed in (SuperGrok OAuth)";
    xaiAuthBadge.className = "badge badge-ok";
    const expiry =
      typeof auth.expires_at_ms === "number" && auth.expires_at_ms > 0
        ? ` Access token renews automatically on wake (expires ${new Date(auth.expires_at_ms).toLocaleTimeString()}).`
        : " Access token renews automatically on wake.";
    xaiAuthDetail.textContent = `OAuth credentials stored locally (0600).${expiry}`;
    btnXaiSignout.disabled = false;
  } else if (auth.source === "api_key") {
    xaiAuthBadge.textContent = "Signed in (XAI_API_KEY)";
    xaiAuthBadge.className = "badge badge-ok";
    xaiAuthDetail.textContent =
      "Authenticated via XAI_API_KEY environment variable.";
    btnXaiSignout.disabled = true;
  } else {
    xaiAuthBadge.textContent = "Not signed in";
    xaiAuthBadge.className = "badge badge-muted";
    xaiAuthDetail.textContent =
      "Sign in with xAI (SuperGrok OAuth) or set XAI_API_KEY to use grok-voice-latest while Awake.";
    btnXaiSignout.disabled = true;
  }
}

function stopOauthPolling() {
  if (oauthPollTimer !== null) {
    clearTimeout(oauthPollTimer);
    oauthPollTimer = null;
  }
}

async function refreshXaiAuth() {
  if (!invoke) return;
  try {
    renderXaiAuth(await invoke("xai_auth_status"));
  } catch (err) {
    setError(err);
  }
}

async function refreshDaemonStatus() {
  if (!invoke) return;
  try {
    const st = await invoke("status");
    setError(null);
    renderStatus(st);
  } catch (err) {
    setError(`Daemon unreachable: ${err}`);
  }
}

function scheduleOauthPoll(intervalSec) {
  stopOauthPolling();
  const delayMs = Math.max(1, Number(intervalSec) || 5) * 1000;
  oauthPollTimer = setTimeout(async () => {
    oauthPollTimer = null;
    if (!invoke) return;
    try {
      const res = await invoke("xai_oauth_poll");
      if (res.status === "pending") {
        xaiOauthStatus.textContent = "Waiting for authorization…";
        scheduleOauthPoll(res.interval_sec || intervalSec);
      } else if (res.status === "slow_down") {
        xaiOauthStatus.textContent = "Waiting for authorization (backing off)…";
        scheduleOauthPoll(res.interval_sec || intervalSec + 5);
      } else if (res.status === "complete") {
        xaiOauthBox.hidden = true;
        currentVerificationUrl = null;
        btnXaiSignin.disabled = false;
        setError(null);
        await refreshXaiAuth();
        await refreshDaemonStatus();
      } else if (res.status === "expired" || res.status === "denied") {
        xaiOauthBox.hidden = true;
        currentVerificationUrl = null;
        btnXaiSignin.disabled = false;
        setError(res.message || `xAI sign-in ${res.status}`);
      }
    } catch (err) {
      xaiOauthBox.hidden = true;
      currentVerificationUrl = null;
      btnXaiSignin.disabled = false;
      setError(`xAI sign-in failed: ${err}`);
    }
  }, delayMs);
}

async function runCommand(cmd, args = {}) {
  if (!invoke) return;
  try {
    const status = await invoke(cmd, args);
    setError(null);
    renderStatus(status);
  } catch (err) {
    setError(err);
  }
}

btnWake.addEventListener("click", () => runCommand("wake"));
btnSleep.addEventListener("click", () => runCommand("sleep"));
btnHibernate.addEventListener("click", () => runCommand("hibernate"));
btnResume.addEventListener("click", () => runCommand("resume"));
btnMute.addEventListener("click", () =>
  runCommand("set_mic_mute", { muted: !(lastStatus && lastStatus.mic_muted) }),
);

btnOpenSoulFolder.addEventListener("click", async () => {
  if (!invoke) return;
  btnOpenSoulFolder.disabled = true;
  try {
    const openedPath = await invoke("open_soul_folder");
    if (typeof openedPath === "string" && openedPath.length > 0) {
      syncSoulDir(openedPath);
    }
    showInlineOk(soulOk, soulError, "soul", "Opened soul folder");
  } catch (err) {
    showInlineError(soulOk, soulError, "soul", err);
  } finally {
    btnOpenSoulFolder.disabled = false;
  }
});

btnReloadSoul.addEventListener("click", async () => {
  if (!invoke) return;
  btnReloadSoul.disabled = true;
  try {
    const status = await invoke("reload_soul");
    setError(null);
    renderStatus(status);
    if (status?.soul && !status.soul.ok) {
      showInlineError(
        soulOk,
        soulError,
        "soul",
        status.soul.reason || "Soul pack invalid",
      );
    } else if (status?.soul_reload_pending) {
      showInlineOk(
        soulOk,
        soulError,
        "soul",
        "Reload queued (applies on next wake)",
      );
    } else {
      showInlineOk(soulOk, soulError, "soul", "Soul pack reloaded");
    }
  } catch (err) {
    showInlineError(soulOk, soulError, "soul", err);
  } finally {
    btnReloadSoul.disabled = false;
  }
});

btnHudMini.addEventListener("click", async () => {
  if (!invoke) return;
  try {
    const mode = await invoke("set_hud_mode", { mode: "mini" });
    setError(null);
    renderHudModeButtons(mode);
  } catch (err) {
    setError(err);
  }
});

btnHudFull.addEventListener("click", async () => {
  if (!invoke) return;
  try {
    const mode = await invoke("set_hud_mode", { mode: "full" });
    setError(null);
    renderHudModeButtons(mode);
  } catch (err) {
    setError(err);
  }
});

btnHudHide.addEventListener("click", async () => {
  if (!invoke) return;
  try {
    await invoke("hide_hud");
    setError(null);
  } catch (err) {
    setError(err);
  }
});

backendSelect.addEventListener("change", () => {
  backendDirty = true;
});
xaiVoiceSelect.addEventListener("change", () => {
  backendDirty = true;
});

btnApplyBackend.addEventListener("click", async () => {
  if (!invoke) return;
  const backend = backendSelect.value;
  const voice = xaiVoiceSelect.value;
  btnApplyBackend.disabled = true;
  try {
    const status = await invoke("set_backend", { backend, voice });
    backendDirty = false;
    setError(null);
    renderStatus(status);
  } catch (err) {
    setError(err);
  } finally {
    btnApplyBackend.disabled = false;
  }
});

function markBargeInDirty() {
  bargeInDirty = true;
  updateBargeInReadouts();
  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
}

bargeInEnabled.addEventListener("change", markBargeInDirty);
bargeInRms.addEventListener("input", markBargeInDirty);
bargeInMs.addEventListener("input", markBargeInDirty);
bargeInThreshold.addEventListener("input", markBargeInDirty);

async function submitBargeIn() {
  if (!invoke) return;
  const payload = {
    enabled: bargeInEnabled.checked,
    hold_ms: Math.round(Number(bargeInMs.value)),
    min_rms: Number(bargeInRms.value),
    vad_threshold: Number(bargeInThreshold.value),
  };
  if (typeof currentAecDelayMs === "number") {
    payload.aec_delay_ms = currentAecDelayMs;
  }
  btnApplyBargeIn.disabled = true;
  btnResetBargeIn.disabled = true;
  try {
    const status = await invoke("set_barge_in", { bargeIn: payload });
    bargeInDirty = false;
    setError(null);
    renderStatus(status);
    showInlineOk(bargeInOk, bargeInError, "barge-in", "Saved");
  } catch (err) {
    showInlineError(bargeInOk, bargeInError, "barge-in", err);
  } finally {
    btnApplyBargeIn.disabled = false;
    btnResetBargeIn.disabled = false;
  }
}

btnApplyBargeIn.addEventListener("click", submitBargeIn);
btnResetBargeIn.addEventListener("click", async () => {
  bargeInDirty = true;
  applyBargeInToInputs(DEFAULT_BARGE_IN);
  await submitBargeIn();
});

function markPhrasesDirty() {
  phrasesDirty = true;
  clearInlineFeedback(phrasesOk, phrasesError, "phrases");
}

phrasesWake.addEventListener("input", markPhrasesDirty);
phrasesSleep.addEventListener("input", markPhrasesDirty);
phrasesHibernate.addEventListener("input", markPhrasesDirty);

async function submitPhrases() {
  if (!invoke) return;
  const payload = {
    wake: parsePhraseLines(phrasesWake.value),
    sleep: parsePhraseLines(phrasesSleep.value),
    hibernate: parsePhraseLines(phrasesHibernate.value),
  };
  btnApplyPhrases.disabled = true;
  btnResetPhrases.disabled = true;
  try {
    const status = await invoke("set_phrases", { phrases: payload });
    phrasesDirty = false;
    setError(null);
    renderStatus(status);
    showInlineOk(phrasesOk, phrasesError, "phrases", "Saved & KWS reloaded");
  } catch (err) {
    showInlineError(phrasesOk, phrasesError, "phrases", err);
  } finally {
    btnApplyPhrases.disabled = false;
    btnResetPhrases.disabled = false;
  }
}

btnApplyPhrases.addEventListener("click", submitPhrases);
btnResetPhrases.addEventListener("click", async () => {
  phrasesDirty = true;
  applyPhrasesToInputs(DEFAULT_PHRASES);
  await submitPhrases();
});

function markToolsDirty() {
  toolsDirty = true;
  updateToolsUiState();
  clearInlineFeedback(toolsOk, toolsError, "tools");
}

toolsEnabled.addEventListener("change", markToolsDirty);
toolsConfirmTimeout.addEventListener("input", markToolsDirty);
toolsAllowAll.addEventListener("change", markToolsDirty);
toolsScreenCapture.addEventListener("change", markToolsDirty);
toolsVisionProvider.addEventListener("change", () => {
  const provider = toolsVisionProvider.value;
  if (provider === "xai") {
    const currentXai = toolsVisionXaiModel.value.trim();
    if (currentXai.length === 0 || currentXai.toLowerCase().startsWith("gemini-")) {
      toolsVisionXaiModel.value = DEFAULT_TOOLS.vision_xai_model;
    }
  } else if (provider === "gemini") {
    const currentGemini = toolsVisionGeminiModel.value.trim();
    if (currentGemini.length === 0 || currentGemini.toLowerCase().startsWith("grok-")) {
      toolsVisionGeminiModel.value = DEFAULT_TOOLS.vision_gemini_model;
    }
  }
  markToolsDirty();
});
toolsVisionXaiModel.addEventListener("input", markToolsDirty);
toolsVisionGeminiModel.addEventListener("input", markToolsDirty);
toolsVisionLocalEndpoint.addEventListener("input", markToolsDirty);
toolsVisionLocalModel.addEventListener("input", markToolsDirty);
toolsOrcaEnabled.addEventListener("change", markToolsDirty);
toolsOrcaEnv.addEventListener("input", markToolsDirty);
toolsShellEnabled.addEventListener("change", () => {
  if (!toolsShellEnabled.checked) {
    selectedShellMode = "ask";
  }
  markToolsDirty();
});
toolsResetYoloOnSleep.addEventListener("change", markToolsDirty);
toolsShellTimeout.addEventListener("input", markToolsDirty);

for (const btn of [btnShellModeAsk, btnShellModeTaint, btnShellModeFull]) {
  btn.addEventListener("click", () => {
    if (!toolsShellEnabled.checked) return;
    selectedShellMode = normalizeShellMode(btn.dataset.shellMode);
    markToolsDirty();
  });
}

function openYoloConfirmDialog() {
  yoloConfirmDialog.hidden = false;
  requestAnimationFrame(() => {
    btnYoloConfirmCancel.focus();
  });
}

function closeYoloConfirmDialog() {
  yoloConfirmDialog.hidden = true;
}

btnYoloConfirmCancel.addEventListener("click", closeYoloConfirmDialog);
yoloConfirmDialog.addEventListener("click", (e) => {
  if (e.target === yoloConfirmDialog) {
    closeYoloConfirmDialog();
  }
});
window.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !yoloConfirmDialog.hidden) {
    closeYoloConfirmDialog();
  }
});

async function submitTools() {
  if (!invoke) return;
  const localEndpoint = toolsVisionLocalEndpoint.value.trim();
  const localModel = toolsVisionLocalModel.value.trim();
  const orcaEnv = toolsOrcaEnv.value.trim();
  const xaiModel = toolsVisionXaiModel.value.trim() || DEFAULT_TOOLS.vision_xai_model;
  const geminiModel =
    toolsVisionGeminiModel.value.trim() || DEFAULT_TOOLS.vision_gemini_model;

  const sanitizedOverrides = {};
  for (const [toolName, overrideVal] of Object.entries(currentPerToolOverrides)) {
    if (toolName === "run_shell" && overrideVal === "read_only") continue;
    if (
      overrideVal === "read_only" ||
      overrideVal === "confirm_required" ||
      overrideVal === "disabled"
    ) {
      sanitizedOverrides[toolName] = overrideVal;
    }
  }

  const parsedTimeout = Number(toolsShellTimeout.value);
  const shellTimeoutSecs =
    toolsShellTimeout.value.trim().length > 0 && Number.isFinite(parsedTimeout)
      ? Math.round(parsedTimeout)
      : DEFAULT_TOOLS.shell_timeout_secs;
  const shellEnabled = toolsShellEnabled.checked;
  const shellMode = shellEnabled ? normalizeShellMode(selectedShellMode) : "ask";

  const payload = {
    enabled: toolsEnabled.checked,
    confirm_timeout_secs: Math.round(Number(toolsConfirmTimeout.value)),
    screen_capture_enabled: toolsScreenCapture.checked,
    vision_provider: toolsVisionProvider.value,
    vision_xai_model: xaiModel,
    vision_gemini_model: geminiModel,
    vision_local_endpoint: localEndpoint.length > 0 ? localEndpoint : null,
    vision_local_model: localModel.length > 0 ? localModel : null,
    orca_enabled: toolsOrcaEnabled.checked,
    orca_environment: orcaEnv.length > 0 ? orcaEnv : null,
    mcp_servers: currentMcpServers.map((srv) => ({
      id: srv.id,
      enabled: Boolean(srv.enabled),
      transport: srv.transport,
      default_tier: srv.default_tier,
    })),
    per_tool_overrides: sanitizedOverrides,
    allow_all_standard_tools: toolsAllowAll.checked,
    shell_enabled: shellEnabled,
    shell_mode: shellMode,
    reset_yolo_on_sleep: toolsResetYoloOnSleep.checked,
    shell_timeout_secs: shellTimeoutSecs,
  };

  btnToolsApply.disabled = true;
  btnToolsReset.disabled = true;
  try {
    const status = await invoke("set_tools_settings", { tools: payload });
    toolsDirty = false;
    dirtyOverrideTools.clear();
    persistedShellMode = shellMode;
    setError(null);
    renderStatus(status);
    showInlineOk(toolsOk, toolsError, "tools", "Saved");
  } catch (err) {
    showInlineError(toolsOk, toolsError, "tools", err);
  } finally {
    btnToolsApply.disabled = false;
    btnToolsReset.disabled = false;
  }
}

btnYoloConfirmArm.addEventListener("click", async () => {
  closeYoloConfirmDialog();
  await submitTools();
});

btnToolsApply.addEventListener("click", () => {
  const armingFullYolo =
    toolsShellEnabled.checked &&
    selectedShellMode === "full_yolo" &&
    persistedShellMode !== "full_yolo";
  if (armingFullYolo) {
    openYoloConfirmDialog();
    return;
  }
  submitTools();
});

btnToolsReset.addEventListener("click", async () => {
  toolsDirty = true;
  dirtyOverrideTools.clear();
  applyToolsToInputs({
    ...DEFAULT_TOOLS,
    vision_gemini_configured: currentGeminiConfigured,
    mcp_servers: currentMcpServers,
  });
  await submitTools();
});

btnXaiSignin.addEventListener("click", async () => {
  if (!invoke) return;
  stopOauthPolling();
  setError(null);
  btnXaiSignin.disabled = true;
  try {
    const started = await invoke("xai_oauth_start");
    currentVerificationUrl = started.verification_url;
    xaiUserCode.textContent = started.user_code;
    xaiOauthStatus.textContent = "Waiting for authorization…";
    xaiOauthBox.hidden = false;
    scheduleOauthPoll(started.interval_sec || 5);
  } catch (err) {
    btnXaiSignin.disabled = false;
    setError(`Failed to start xAI sign-in: ${err}`);
  }
});

btnOpenXaiUrl.addEventListener("click", async () => {
  if (!invoke || !currentVerificationUrl) return;
  try {
    await invoke("open_xai_verification_url", { url: currentVerificationUrl });
    setError(null);
  } catch (err) {
    setError(err);
  }
});

btnXaiSignout.addEventListener("click", async () => {
  if (!invoke) return;
  stopOauthPolling();
  xaiOauthBox.hidden = true;
  currentVerificationUrl = null;
  btnXaiSignin.disabled = false;
  try {
    await invoke("xai_oauth_sign_out");
    setError(null);
    await refreshXaiAuth();
    await refreshDaemonStatus();
  } catch (err) {
    setError(err);
  }
});

window.addEventListener("beforeunload", stopOauthPolling);

async function init() {
  if (listen) {
    await listen("softwake://status", (e) => {
      setError(null);
      renderStatus(e.payload);
    });
    await listen("softwake://setup", (e) => renderSetup(e.payload));
    await listen("softwake://hud-mode", (e) => {
      if (typeof e.payload === "string") renderHudModeButtons(e.payload);
    });
    await listen("softwake://focus-section", (e) => {
      if (e.payload === "shell" && cardShell) {
        cardShell.scrollIntoView({ behavior: "smooth", block: "center" });
        cardShell.classList.remove("section-focus-highlight");
        void cardShell.offsetWidth;
        cardShell.classList.add("section-focus-highlight");
      }
    });
    await listen("softwake://xai-auth", (e) => renderXaiAuth(e.payload));
    await listen("softwake://disconnected", () => {
      setError("Daemon unreachable — reconnecting…");
    });
    await listen("softwake://event", (e) => {
      const ev = e.payload;
      if (!ev || !ev.event) return;
      if (ev.event === "state_changed") {
        setError(null);
        renderStatus({
          ...(lastStatus || {}),
          state: ev.state,
          turn_phase: ev.turn_phase,
          mic_muted: ev.mic_muted,
          capture_running: ev.capture_running,
          backend: ev.backend || lastStatus?.backend,
          xai_signed_in:
            typeof ev.xai_signed_in === "boolean"
              ? ev.xai_signed_in
              : lastStatus?.xai_signed_in,
          xai_voice: ev.xai_voice || lastStatus?.xai_voice,
          soul: { ok: Boolean(ev.soul_ready) },
          detail: ev.detail || lastStatus?.detail,
        });
      } else if (ev.event === "turn_phase_changed") {
        renderPhase(ev.phase);
      } else if (ev.event === "settings_changed") {
        if (lastStatus) {
          lastStatus = {
            ...lastStatus,
            barge_in: ev.barge_in || lastStatus.barge_in,
            phrases: ev.phrases || lastStatus.phrases,
          };
        }
        if (ev.barge_in) {
          syncBargeInFromDaemon(ev.barge_in);
        }
        if (ev.phrases) {
          syncPhrasesFromDaemon(ev.phrases);
        }
      } else if (ev.event === "tools_settings_changed") {
        if (lastStatus && ev.tools) {
          lastStatus = {
            ...lastStatus,
            tools: ev.tools,
          };
        }
        if (ev.tools) {
          syncToolsFromDaemon(ev.tools);
        }
      } else if (ev.event === "error") {
        setError(ev.message);
      }
    });
  }

  updateBargeInReadouts();
  updateToolsUiState();

  if (invoke) {
    invoke("app_build_info")
      .then((info) => {
        buildStamp.textContent = `UI ${info.label}`;
      })
      .catch(() => {});
    invoke("get_hud_mode")
      .then((mode) => renderHudModeButtons(mode))
      .catch(() => {});
    await refreshXaiAuth();
    await refreshDaemonStatus();
    try {
      renderSetup(await invoke("setup_status"));
    } catch {
      // Updated via push event once daemon connects.
    }
  }
}

init();
