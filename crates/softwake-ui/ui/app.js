const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

// Header & Global Feedback
const statePill = document.getElementById("state-pill");
const phasePill = document.getElementById("phase-pill");
const btnWake = document.getElementById("btn-wake");
const btnSleep = document.getElementById("btn-sleep");
const btnHibernate = document.getElementById("btn-hibernate");
const btnResume = document.getElementById("btn-resume");
const btnMute = document.getElementById("btn-mute");
const errorBanner = document.getElementById("error-banner");
const buildStamp = document.getElementById("build-stamp");

// Left Navigation & Panels
const navTablist = document.getElementById("nav-tablist");
const navTabStatus = document.getElementById("nav-tab-status");
const navTabVoice = document.getElementById("nav-tab-voice");
const navTabListening = document.getElementById("nav-tab-listening");
const navTabTools = document.getElementById("nav-tab-tools");
const navTabShell = document.getElementById("nav-tab-shell");
const navTabAccounts = document.getElementById("nav-tab-accounts");

const navDotStatus = document.getElementById("nav-dot-status");
const navDotVoice = document.getElementById("nav-dot-voice");
const navDotListening = document.getElementById("nav-dot-listening");
const navDotTools = document.getElementById("nav-dot-tools");
const navDotShell = document.getElementById("nav-dot-shell");
const navDotAccounts = document.getElementById("nav-dot-accounts");

const navDirtySrStatus = document.getElementById("nav-dirty-sr-status");
const navDirtySrVoice = document.getElementById("nav-dirty-sr-voice");
const navDirtySrListening = document.getElementById("nav-dirty-sr-listening");
const navDirtySrTools = document.getElementById("nav-dirty-sr-tools");
const navDirtySrShell = document.getElementById("nav-dirty-sr-shell");
const navDirtySrAccounts = document.getElementById("nav-dirty-sr-accounts");
const navShellYoloBadge = document.getElementById("nav-shell-yolo-badge");

const panelsScroll = document.getElementById("panels-scroll");
const panelStatus = document.getElementById("panel-status");
const panelVoice = document.getElementById("panel-voice");
const panelListening = document.getElementById("panel-listening");
const panelTools = document.getElementById("panel-tools");
const panelShell = document.getElementById("panel-shell");
const panelAccounts = document.getElementById("panel-accounts");

const headingStatus = document.getElementById("heading-status");
const headingVoice = document.getElementById("heading-voice");
const headingListening = document.getElementById("heading-listening");
const headingTools = document.getElementById("heading-tools");
const headingShell = document.getElementById("heading-shell");
const headingAccounts = document.getElementById("heading-accounts");

// Pinned Apply Bar
const applyStatusDot = document.getElementById("apply-status-dot");
const applyStatus = document.getElementById("apply-status");
const btnApplyJump = document.getElementById("btn-apply-jump");
const btnDiscardChanges = document.getElementById("btn-discard-changes");
const btnApplyChanges = document.getElementById("btn-apply-changes");

// 1. Status Section
const backendValue = document.getElementById("backend-value");
const captureValue = document.getElementById("capture-value");
const muteValue = document.getElementById("mute-value");
const soulValue = document.getElementById("soul-value");
const setupValue = document.getElementById("setup-value");
const detailValue = document.getElementById("detail-value");
const soulDirValue = document.getElementById("soul-dir-value");
const soulOk = document.getElementById("soul-ok");
const soulError = document.getElementById("soul-error");
const btnOpenSoulFolder = document.getElementById("btn-open-soul-folder");
const btnReloadSoul = document.getElementById("btn-reload-soul");
const btnHudMini = document.getElementById("btn-hud-mini");
const btnHudFull = document.getElementById("btn-hud-full");
const btnHudHide = document.getElementById("btn-hud-hide");

// 2. Voice Section
const backendFieldGrid = document.getElementById("backend-field-grid");
const backendSelect = document.getElementById("backend-select");
const xaiVoiceField = document.getElementById("xai-voice-field");
const xaiVoiceSelect = document.getElementById("xai-voice-select");
const backendDesc = document.getElementById("backend-desc");
const cascadedFields = document.getElementById("cascaded-fields");
const btnPresetHybrid = document.getElementById("btn-preset-hybrid");
const btnPresetCloudFast = document.getElementById("btn-preset-cloud-fast");
const btnPresetCustom = document.getElementById("btn-preset-custom");
const cascadedPresetHint = document.getElementById("cascaded-preset-hint");

const cascadedSttBadge = document.getElementById("cascaded-stt-badge");
const cascadedSttProvider = document.getElementById("cascaded-stt-provider");
const cascadedSttKeySlot = document.getElementById("cascaded-stt-key-slot");
const cascadedSttExtra = document.getElementById("cascaded-stt-extra");
const cascadedSttModel = document.getElementById("cascaded-stt-model");
const cascadedSttUrlOpen = document.getElementById("cascaded-stt-url-open");
const cascadedSttAdvanced = document.getElementById("cascaded-stt-advanced");
const cascadedSttAdvancedBody = document.getElementById("cascaded-stt-advanced-body");
const cascadedSttUrlField = document.getElementById("cascaded-stt-url-field");
const cascadedSttBaseUrl = document.getElementById("cascaded-stt-base-url");

const cascadedLlmBadge = document.getElementById("cascaded-llm-badge");
const cascadedLlmProvider = document.getElementById("cascaded-llm-provider");
const cascadedLlmKeySlot = document.getElementById("cascaded-llm-key-slot");
const cascadedLlmExtra = document.getElementById("cascaded-llm-extra");
const cascadedLlmModel = document.getElementById("cascaded-llm-model");
const cascadedLlmUrlOpen = document.getElementById("cascaded-llm-url-open");
const cascadedLlmAdvanced = document.getElementById("cascaded-llm-advanced");
const cascadedLlmAdvancedBody = document.getElementById("cascaded-llm-advanced-body");
const cascadedLlmUrlField = document.getElementById("cascaded-llm-url-field");
const cascadedLlmBaseUrl = document.getElementById("cascaded-llm-base-url");

const cascadedTtsBadge = document.getElementById("cascaded-tts-badge");
const cascadedTtsProvider = document.getElementById("cascaded-tts-provider");
const cascadedTtsKeySlot = document.getElementById("cascaded-tts-key-slot");
const cascadedTtsExtra = document.getElementById("cascaded-tts-extra");
const cascadedTtsVoiceModelGrid = document.getElementById("cascaded-tts-voice-model-grid");
const cascadedTtsVoice = document.getElementById("cascaded-tts-voice");
const cascadedTtsModelField = document.getElementById("cascaded-tts-model-field");
const cascadedTtsModel = document.getElementById("cascaded-tts-model");
const cascadedTtsUrlOpen = document.getElementById("cascaded-tts-url-open");
const cascadedTtsAdvanced = document.getElementById("cascaded-tts-advanced");
const cascadedTtsAdvancedBody = document.getElementById("cascaded-tts-advanced-body");
const cascadedTtsUrlField = document.getElementById("cascaded-tts-url-field");
const cascadedTtsBaseUrl = document.getElementById("cascaded-tts-base-url");

const backendOk = document.getElementById("backend-ok");
const backendError = document.getElementById("backend-error");

// 3. Listening Section
const phrasesWake = document.getElementById("phrases-wake");
const phrasesSleep = document.getElementById("phrases-sleep");
const phrasesHibernate = document.getElementById("phrases-hibernate");
const phrasesOk = document.getElementById("phrases-ok");
const phrasesError = document.getElementById("phrases-error");
const btnResetPhrases = document.getElementById("btn-reset-phrases");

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
const thinkingBargeInGroup = document.getElementById("thinking-barge-in-group");
const cascadedThinkingBargeIn = document.getElementById("cascaded-thinking-barge-in");
const bargeInOk = document.getElementById("barge-in-ok");
const bargeInError = document.getElementById("barge-in-error");
const btnResetBargeIn = document.getElementById("btn-reset-barge-in");

// 4. Tools Section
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
const toolsOk = document.getElementById("tools-ok");
const toolsError = document.getElementById("tools-error");
const btnToolsReset = document.getElementById("btn-tools-reset");

// 5. Shell Section
const cardShell = document.getElementById("card-shell");
const toolsShellEnabled = document.getElementById("tools-shell-enabled");
const btnShellModeAsk = document.getElementById("btn-shell-mode-ask");
const btnShellModeTaint = document.getElementById("btn-shell-mode-taint");
const btnShellModeFull = document.getElementById("btn-shell-mode-full");
const toolsShellModeDesc = document.getElementById("tools-shell-mode-desc");
const toolsResetYoloRow = document.getElementById("tools-reset-yolo-row");
const toolsResetYoloOnSleep = document.getElementById("tools-reset-yolo-on-sleep");
const toolsShellTimeoutRow = document.getElementById("tools-shell-timeout-row");
const toolsShellTimeout = document.getElementById("tools-shell-timeout");
const shellOk = document.getElementById("shell-ok");
const shellError = document.getElementById("shell-error");
const btnShellReset = document.getElementById("btn-shell-reset");
const yoloConfirmDialog = document.getElementById("yolo-confirm-dialog");
const btnYoloConfirmCancel = document.getElementById("btn-yolo-confirm-cancel");
const btnYoloConfirmArm = document.getElementById("btn-yolo-confirm-arm");

// 6. Accounts Section
const allApiKeysSummary = document.getElementById("all-api-keys-summary");
const allApiKeysList = document.getElementById("all-api-keys-list");
const cardXaiAccount = document.getElementById("card-xai-account");
const xaiAuthBadge = document.getElementById("xai-auth-badge");
const xaiAuthDetail = document.getElementById("xai-auth-detail");
const xaiOauthBox = document.getElementById("xai-oauth-box");
const xaiUserCode = document.getElementById("xai-user-code");
const btnOpenXaiUrl = document.getElementById("btn-open-xai-url");
const xaiOauthStatus = document.getElementById("xai-oauth-status");
const btnXaiSignin = document.getElementById("btn-xai-signin");
const btnXaiSignout = document.getElementById("btn-xai-signout");

const ACTIVE_SECTION_STORAGE_KEY = "softwake.controls.activeSection";
const SECTION_ORDER = ["status", "voice", "listening", "tools", "shell", "accounts"];
const SECTION_LABELS = {
  status: "Status",
  voice: "Voice",
  listening: "Listening",
  tools: "Tools",
  shell: "Shell",
  accounts: "Accounts",
};
const SECTION_UI = {
  status: {
    tab: navTabStatus,
    dot: navDotStatus,
    sr: navDirtySrStatus,
    panel: panelStatus,
    heading: headingStatus,
  },
  voice: {
    tab: navTabVoice,
    dot: navDotVoice,
    sr: navDirtySrVoice,
    panel: panelVoice,
    heading: headingVoice,
  },
  listening: {
    tab: navTabListening,
    dot: navDotListening,
    sr: navDirtySrListening,
    panel: panelListening,
    heading: headingListening,
  },
  tools: {
    tab: navTabTools,
    dot: navDotTools,
    sr: navDirtySrTools,
    panel: panelTools,
    heading: headingTools,
  },
  shell: {
    tab: navTabShell,
    dot: navDotShell,
    sr: navDirtySrShell,
    panel: panelShell,
    heading: headingShell,
  },
  accounts: {
    tab: navTabAccounts,
    dot: navDotAccounts,
    sr: navDirtySrAccounts,
    panel: panelAccounts,
    heading: headingAccounts,
  },
};

const BACKEND_DESCRIPTIONS = {
  local: "Private. Nothing leaves this computer. The language model needs a GPU.",
  cascaded:
    "Softwake turns your speech into text, a cloud model writes the reply, and a voice reads it out. Pick a preset or set each part.",
  "xai-s2s":
    "One xAI connection listens and speaks. Fastest replies. Needs xAI sign-in.",
};

const CASCADED_PRESETS = {
  hybrid: {
    stt_provider: "local-moonshine",
    llm_provider: "xai",
    tts_provider: "local-kokoro",
  },
  cloud_fast: {
    stt_provider: "deepgram",
    llm_provider: "xai",
    tts_provider: "elevenlabs",
  },
};

const CASCADED_PRESET_HINTS = {
  hybrid:
    "Recommended. Listens and speaks on this computer, thinks in the cloud. Replies in about a second, and only the language model costs money.",
  cloud_fast:
    "All three parts in the cloud. Best on a laptop without a GPU. Each part is billed by its provider.",
  custom: "You've changed a part. Pick a preset to reset all three.",
};

const DEFAULT_CASCADED = {
  stt_provider: "local-moonshine",
  stt_model: null,
  stt_base_url: null,
  stt_language: null,
  llm_provider: "xai",
  llm_model: null,
  llm_base_url: null,
  tts_provider: "local-kokoro",
  tts_model: null,
  tts_voice: null,
  tts_base_url: null,
  allow_thinking_barge_in: true,
};

const PROVIDER_KEYS_META = [
  { id: "openai", name: "OpenAI", article: "an", envVar: "OPENAI_API_KEY" },
  { id: "anthropic", name: "Anthropic", article: "an", envVar: "ANTHROPIC_API_KEY" },
  {
    id: "gemini",
    name: "Google Gemini",
    article: "a",
    envVar: "GEMINI_API_KEY",
    extraHint: "Used by Gemini LLM, speech-to-text, text-to-speech, and Screen vision.",
  },
  { id: "openrouter", name: "OpenRouter", article: "an", envVar: "OPENROUTER_API_KEY" },
  { id: "xai", name: "xAI", article: "an", envVar: "XAI_API_KEY" },
  { id: "groq", name: "Groq", article: "a", envVar: "GROQ_API_KEY" },
  { id: "deepgram", name: "Deepgram", article: "a", envVar: "DEEPGRAM_API_KEY" },
  { id: "elevenlabs", name: "ElevenLabs", article: "an", envVar: "ELEVENLABS_API_KEY" },
];

const PROVIDER_META_BY_ID = Object.fromEntries(
  PROVIDER_KEYS_META.map((item) => [item.id, item]),
);

const LOCAL_STAGE_PROVIDERS = new Set(["local-moonshine", "local-kokoro", "local-llama"]);

const STT_PLACEHOLDERS = {
  deepgram: { model: "nova-3", baseUrl: "https://api.deepgram.com" },
  openai: { model: "gpt-4o-mini-transcribe", baseUrl: "https://api.openai.com/v1" },
  xai: { model: "grok-voice-transcribe-2.0", baseUrl: "https://api.x.ai/v1" },
  gemini: {
    model: "gemini-4-neon",
    baseUrl: "https://generativelanguage.googleapis.com",
  },
  groq: {
    model: "whisper-large-v3-turbo",
    baseUrl: "https://api.groq.com/openai/v1",
  },
  "custom-openai": { model: "whisper-1", baseUrl: "http://127.0.0.1:8080/v1" },
};

const LLM_PLACEHOLDERS = {
  xai: { model: "grok-3-mini-fast", baseUrl: "https://api.x.ai/v1" },
  gemini: {
    model: "gemini-4-neon",
    baseUrl: "https://generativelanguage.googleapis.com",
  },
  anthropic: { model: "claude-sonnet-4-5", baseUrl: "https://api.anthropic.com" },
  openai: { model: "gpt-4o-mini", baseUrl: "https://api.openai.com/v1" },
  openrouter: { model: "openai/gpt-4o-mini", baseUrl: "https://openrouter.ai/api/v1" },
  "custom-openai": { model: "gpt-4o-mini", baseUrl: "http://127.0.0.1:8080/v1" },
  "local-llama": {
    model: "qwen2.5-3b-instruct",
    baseUrl: "http://127.0.0.1:8080/v1 (optional for managed llama-server)",
  },
};

const TTS_PLACEHOLDERS = {
  openai: {
    voice: "alloy",
    model: "gpt-4o-mini-tts",
    baseUrl: "https://api.openai.com/v1",
  },
  xai: { voice: "eve", model: "", baseUrl: "https://api.x.ai/v1" },
  gemini: {
    voice: "Kore",
    model: "gemini-3.8-flash-tts",
    baseUrl: "https://generativelanguage.googleapis.com",
  },
  elevenlabs: {
    voice: "JBFqnCBsd6RMkjVDRZzb",
    model: "eleven_flash_v2_5",
    baseUrl: "https://api.elevenlabs.io",
  },
  "custom-openai": {
    voice: "alloy",
    model: "gpt-4o-mini-tts",
    baseUrl: "http://127.0.0.1:8080/v1",
  },
};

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

let activeSection = "status";
const panelScrollTops = {
  status: 0,
  voice: 0,
  listening: 0,
  tools: 0,
  shell: 0,
  accounts: 0,
};

let lastStatus = null;
let lastAppliedBargeIn = { ...DEFAULT_BARGE_IN };
let lastAppliedPhrases = {
  wake: [...DEFAULT_PHRASES.wake],
  sleep: [...DEFAULT_PHRASES.sleep],
  hibernate: [...DEFAULT_PHRASES.hibernate],
};
let lastAppliedTools = { ...DEFAULT_TOOLS, mcp_servers: [] };

let backendDirty = false;
let cascadedDirty = false;
let thinkingBargeInDirty = false;
let bargeInDirty = false;
let phrasesDirty = false;
let toolsDirty = false;
let toolsPanelDirty = false;
let shellPanelDirty = false;

let isApplying = false;
let applyTransientState = null; // null | { kind: "ok" } | { kind: "error", section: string, message: string }
let applyOkTimer = null;
let applyJumpTarget = null;

let currentMcpServers = [];
let currentPerToolOverrides = {};
let currentGeminiConfigured = false;
const dirtyOverrideTools = new Set();
let selectedShellMode = "ask";
let persistedShellMode = "ask";
let persistedShellEnabled = false;
let currentAecDelayMs = null;
let currentVerificationUrl = null;
let oauthPollTimer = null;
const inlineTimers = new Map();

let persistedCascaded = { ...DEFAULT_CASCADED };
let activeStageProviders = {
  stt: DEFAULT_CASCADED.stt_provider,
  llm: DEFAULT_CASCADED.llm_provider,
  tts: DEFAULT_CASCADED.tts_provider,
};
const stageFieldCache = { stt: {}, llm: {}, tts: {} };
let providerKeyStatuses = PROVIDER_KEYS_META.map((item) => ({
  provider: item.id,
  configured: false,
  source: "none",
}));
const stageKeyUiState = new Map();
const allKeysUiState = new Map();
const keyInlineErrors = new Map();
let lastStageKeySignature = "";
let lastAllKeysSignature = "";

function readSavedSection() {
  try {
    const saved = window.localStorage?.getItem(ACTIVE_SECTION_STORAGE_KEY);
    if (saved && SECTION_ORDER.includes(saved)) {
      return saved;
    }
  } catch {
    // Ignore storage failures in restricted contexts.
  }
  return "status";
}

function saveActiveSection(section) {
  try {
    window.localStorage?.setItem(ACTIVE_SECTION_STORAGE_KEY, section);
  } catch {
    // Ignore storage failures in restricted contexts.
  }
}

function setActiveSection(section, { focusTab = false, focusHeading = false, resetScroll = false } = {}) {
  const target = SECTION_ORDER.includes(section) ? section : "status";
  if (panelsScroll && SECTION_ORDER.includes(activeSection)) {
    panelScrollTops[activeSection] = panelsScroll.scrollTop || 0;
  }

  activeSection = target;
  saveActiveSection(target);

  for (const key of SECTION_ORDER) {
    const ui = SECTION_UI[key];
    const isActive = key === target;
    ui.tab.classList.toggle("is-active", isActive);
    ui.tab.setAttribute("aria-selected", String(isActive));
    ui.tab.tabIndex = isActive ? 0 : -1;
    ui.panel.hidden = !isActive;
  }

  if (panelsScroll) {
    if (resetScroll) {
      panelScrollTops[target] = 0;
      panelsScroll.scrollTop = 0;
    } else {
      panelsScroll.scrollTop = panelScrollTops[target] || 0;
    }
  }

  if (focusTab) {
    SECTION_UI[target].tab.focus();
  } else if (focusHeading) {
    SECTION_UI[target].heading.focus();
  }
}

function focusSectionFromEvent(section) {
  const normalized = typeof section === "string" ? section.trim().toLowerCase() : "";
  if (!SECTION_ORDER.includes(normalized)) return;
  setActiveSection(normalized, { focusHeading: true, resetScroll: true });
  if (normalized === "shell" && cardShell) {
    cardShell.classList.remove("section-focus-highlight");
    void cardShell.offsetWidth;
    cardShell.classList.add("section-focus-highlight");
  }
}

function formatListEnglish(names) {
  if (names.length === 0) return "";
  if (names.length === 1) return names[0];
  if (names.length === 2) return `${names[0]} and ${names[1]}`;
  return `${names.slice(0, -1).join(", ")}, and ${names[names.length - 1]}`;
}

function getDirtySections() {
  const dirty = [];
  if (backendDirty || cascadedDirty) dirty.push("voice");
  if (phrasesDirty || bargeInDirty || thinkingBargeInDirty) dirty.push("listening");
  if (toolsPanelDirty) dirty.push("tools");
  if (shellPanelDirty) dirty.push("shell");
  return dirty;
}

function hasAnyDirtyChanges() {
  return (
    backendDirty ||
    cascadedDirty ||
    phrasesDirty ||
    bargeInDirty ||
    thinkingBargeInDirty ||
    toolsDirty ||
    toolsPanelDirty ||
    shellPanelDirty
  );
}

function clearApplyOkTimer() {
  if (applyOkTimer !== null) {
    clearTimeout(applyOkTimer);
    applyOkTimer = null;
  }
}

function updateNavShellBadge() {
  if (!navShellYoloBadge) return;
  const activeMode = persistedShellEnabled ? persistedShellMode : "ask";
  if (activeMode === "full_yolo") {
    navShellYoloBadge.textContent = "YOLO";
    navShellYoloBadge.classList.remove("is-taint");
    navShellYoloBadge.hidden = false;
  } else if (activeMode === "taint_aware_yolo") {
    navShellYoloBadge.textContent = "TAINT-YOLO";
    navShellYoloBadge.classList.add("is-taint");
    navShellYoloBadge.hidden = false;
  } else {
    navShellYoloBadge.hidden = true;
  }
}

function updateDirtyAndApplyBar() {
  const dirtySections = getDirtySections();
  const dirtySet = new Set(dirtySections);

  for (const sec of SECTION_ORDER) {
    const ui = SECTION_UI[sec];
    const isDirty = dirtySet.has(sec);
    ui.dot.hidden = !isDirty;
    ui.sr.textContent = isDirty ? ", unsaved changes" : "";
  }

  const anyDirty = dirtySections.length > 0;
  btnDiscardChanges.disabled = isApplying || !anyDirty;
  btnApplyChanges.disabled = isApplying || !anyDirty;

  applyStatusDot.classList.remove("is-dirty", "is-ok", "is-error");
  applyStatus.classList.remove("is-dirty", "is-ok", "is-error");
  btnApplyJump.hidden = true;
  applyJumpTarget = null;

  if (isApplying) {
    applyStatusDot.hidden = true;
    applyStatus.textContent = "Applying…";
    return;
  }

  if (applyTransientState?.kind === "error") {
    applyStatusDot.hidden = false;
    applyStatusDot.classList.add("is-error");
    applyStatus.classList.add("is-error");
    const label = SECTION_LABELS[applyTransientState.section] || "Changes";
    applyStatus.textContent = `${label} didn't apply: ${applyTransientState.message}`;
    applyJumpTarget = applyTransientState.section;
    btnApplyJump.textContent = `Go to ${label}`;
    btnApplyJump.hidden = false;
    return;
  }

  if (anyDirty) {
    applyStatusDot.hidden = false;
    applyStatusDot.classList.add("is-dirty");
    applyStatus.classList.add("is-dirty");
    const names = dirtySections.map((sec) => SECTION_LABELS[sec]);
    applyStatus.textContent = `Unsaved changes in ${formatListEnglish(names)}`;
    return;
  }

  if (applyTransientState?.kind === "ok") {
    applyStatusDot.hidden = false;
    applyStatusDot.classList.add("is-ok");
    applyStatus.classList.add("is-ok");
    applyStatus.textContent = "Applied";
    return;
  }

  applyStatusDot.hidden = true;
  applyStatus.textContent = "All changes applied";
}

function clearApplyTransient() {
  clearApplyOkTimer();
  applyTransientState = null;
}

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
  lastAppliedBargeIn = { ...DEFAULT_BARGE_IN, ...bargeIn };
  currentAecDelayMs =
    typeof bargeIn.aec_delay_ms === "number" ? bargeIn.aec_delay_ms : null;
  if (bargeInDirty) return;
  applyBargeInToInputs(lastAppliedBargeIn);
}

function applyPhrasesToInputs(phrases) {
  phrasesWake.value = Array.isArray(phrases.wake) ? phrases.wake.join("\n") : "";
  phrasesSleep.value = Array.isArray(phrases.sleep) ? phrases.sleep.join("\n") : "";
  phrasesHibernate.value = Array.isArray(phrases.hibernate)
    ? phrases.hibernate.join("\n")
    : "";
}

function syncPhrasesFromDaemon(phrases) {
  if (!phrases) return;
  lastAppliedPhrases = {
    wake: Array.isArray(phrases.wake) ? [...phrases.wake] : [...DEFAULT_PHRASES.wake],
    sleep: Array.isArray(phrases.sleep) ? [...phrases.sleep] : [...DEFAULT_PHRASES.sleep],
    hibernate: Array.isArray(phrases.hibernate)
      ? [...phrases.hibernate]
      : [...DEFAULT_PHRASES.hibernate],
  };
  if (phrasesDirty) return;
  applyPhrasesToInputs(lastAppliedPhrases);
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
        markToolsPanelDirty();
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

function getProviderKeyStatus(providerId) {
  const found = providerKeyStatuses.find((item) => item.provider === providerId);
  if (found) return found;
  return { provider: providerId, configured: false, source: "none" };
}

function requiredKeyForStageProvider(provider) {
  if (PROVIDER_META_BY_ID[provider]) {
    return provider;
  }
  return null;
}

function focusXaiAccountCard() {
  setActiveSection("accounts", { resetScroll: false });
  if (!cardXaiAccount) return;
  if (typeof cardXaiAccount.scrollIntoView === "function") {
    cardXaiAccount.scrollIntoView({ behavior: "smooth", block: "center" });
  }
  cardXaiAccount.classList.remove("section-focus-highlight");
  void cardXaiAccount.offsetWidth;
  cardXaiAccount.classList.add("section-focus-highlight");
  if (btnXaiSignin && !btnXaiSignin.disabled) {
    btnXaiSignin.focus({ preventScroll: true });
  }
}

function setStageBadge(badgeEl, provider) {
  if (LOCAL_STAGE_PROVIDERS.has(provider)) {
    badgeEl.textContent = "On this computer";
    badgeEl.className = "badge badge-muted";
    return;
  }
  const keyProvider = requiredKeyForStageProvider(provider);
  if (!keyProvider) {
    badgeEl.textContent = "Custom endpoint";
    badgeEl.className = "badge badge-muted";
    return;
  }
  const status = getProviderKeyStatus(keyProvider);
  if (status.source === "oauth") {
    badgeEl.textContent = "Signed in";
    badgeEl.className = "badge badge-ok";
  } else if (status.source === "file") {
    badgeEl.textContent = "Key saved";
    badgeEl.className = "badge badge-ok";
  } else if (status.source === "env") {
    badgeEl.textContent = "From environment";
    badgeEl.className = "badge badge-ok";
  } else {
    badgeEl.textContent = "Needs a key";
    badgeEl.className = "badge badge-warn";
  }
}

function normalizeProviderKeyStatuses(list) {
  const byId = new Map();
  if (Array.isArray(list)) {
    for (const item of list) {
      if (item && typeof item.provider === "string") {
        byId.set(item.provider, {
          provider: item.provider,
          configured: Boolean(item.configured),
          source: typeof item.source === "string" ? item.source : "none",
        });
      }
    }
  }
  return PROVIDER_KEYS_META.map(
    (meta) =>
      byId.get(meta.id) || {
        provider: meta.id,
        configured: false,
        source: "none",
      },
  );
}

function syncProviderKeysFromDaemon(statuses) {
  if (!Array.isArray(statuses)) return;
  providerKeyStatuses = normalizeProviderKeyStatuses(statuses);
  updateGeminiStatusHint();
  renderCascadedKeyControls();
  renderAllApiKeysList();
}

async function refreshProviderKeyStatuses() {
  if (!invoke) return;
  try {
    const statuses = await invoke("get_provider_key_statuses");
    syncProviderKeysFromDaemon(statuses);
  } catch {
    // Updated on daemon status push once connected.
  }
}

function buildPasswordKeyRow(
  providerId,
  scopeKey,
  { showCancel = false, onCancel = null, autoFocus = false } = {},
) {
  const meta = PROVIDER_META_BY_ID[providerId];
  const row = document.createElement("div");
  row.className = "key-row";

  const input = document.createElement("input");
  input.type = "password";
  input.autocomplete = "off";
  input.spellcheck = false;
  input.placeholder = `Paste your ${meta.name} API key`;
  input.setAttribute("aria-label", `${meta.name} API key`);

  const saveBtn = document.createElement("button");
  saveBtn.type = "button";
  saveBtn.textContent = "Save key";

  const doSave = async () => {
    const rawKey = input.value;
    // Clear the secret input immediately on submit so it never lingers in the DOM.
    input.value = "";
    const trimmed = rawKey.trim();
    if (!trimmed) {
      keyInlineErrors.set(
        scopeKey,
        `Paste a ${meta.name} API key first, or set ${meta.envVar}.`,
      );
      renderCascadedKeyControls(true);
      renderAllApiKeysList(true);
      return;
    }
    if (!invoke) return;
    saveBtn.disabled = true;
    input.disabled = true;
    keyInlineErrors.delete(scopeKey);
    try {
      const updated = await invoke("set_provider_key", {
        provider: providerId,
        apiKey: trimmed,
      });
      stageKeyUiState.delete(providerId);
      allKeysUiState.delete(providerId);
      keyInlineErrors.delete(`stage:${providerId}`);
      keyInlineErrors.delete(`all:${providerId}`);
      clearInlineFeedback(backendOk, backendError, "backend");
      syncProviderKeysFromDaemon(updated);
    } catch (err) {
      keyInlineErrors.set(scopeKey, String(err));
      renderCascadedKeyControls(true);
      renderAllApiKeysList(true);
    }
  };

  saveBtn.addEventListener("click", doSave);
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      doSave();
    } else if (e.key === "Escape" && showCancel && onCancel) {
      e.preventDefault();
      input.value = "";
      onCancel();
    }
  });

  row.appendChild(input);
  row.appendChild(saveBtn);

  if (showCancel && onCancel) {
    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.textContent = "Cancel";
    cancelBtn.addEventListener("click", () => {
      input.value = "";
      onCancel();
    });
    row.appendChild(cancelBtn);
  }

  if (autoFocus) {
    requestAnimationFrame(() => input.focus());
  }

  return row;
}

function buildRemoveConfirmRow(providerId, scopeKey, uiStateMap) {
  const meta = PROVIDER_META_BY_ID[providerId];
  const box = document.createElement("div");
  box.className = "key-confirm-row";

  const prompt = document.createElement("span");
  prompt.className = "hint";
  prompt.textContent = `Remove the saved ${meta.name} key?`;

  const actions = document.createElement("div");
  actions.className = "key-confirm-actions";

  const confirmBtn = document.createElement("button");
  confirmBtn.type = "button";
  confirmBtn.className = "btn-danger";
  confirmBtn.textContent = "Remove";
  confirmBtn.addEventListener("click", async () => {
    if (!invoke) return;
    confirmBtn.disabled = true;
    keyInlineErrors.delete(scopeKey);
    try {
      const updated = await invoke("remove_provider_key", { provider: providerId });
      stageKeyUiState.delete(providerId);
      allKeysUiState.delete(providerId);
      keyInlineErrors.delete(`stage:${providerId}`);
      keyInlineErrors.delete(`all:${providerId}`);
      syncProviderKeysFromDaemon(updated);
    } catch (err) {
      keyInlineErrors.set(scopeKey, String(err));
      renderCascadedKeyControls(true);
      renderAllApiKeysList(true);
    }
  });

  const cancelBtn = document.createElement("button");
  cancelBtn.type = "button";
  cancelBtn.textContent = "Cancel";
  cancelBtn.addEventListener("click", () => {
    uiStateMap.delete(providerId);
    keyInlineErrors.delete(scopeKey);
    renderCascadedKeyControls(true);
    renderAllApiKeysList(true);
  });

  actions.appendChild(confirmBtn);
  actions.appendChild(cancelBtn);
  box.appendChild(prompt);
  box.appendChild(actions);
  return box;
}

function renderInlineKeySlot(slotEl, providerId, alreadyShownAbove) {
  slotEl.textContent = "";
  const meta = PROVIDER_META_BY_ID[providerId];
  if (!meta) {
    slotEl.hidden = true;
    return;
  }
  slotEl.hidden = false;

  if (alreadyShownAbove) {
    const sharedHint = document.createElement("p");
    sharedHint.className = "hint";
    sharedHint.textContent = `Uses the ${meta.name} key above.`;
    slotEl.appendChild(sharedHint);
    return;
  }

  const status = getProviderKeyStatus(providerId);
  const scopeKey = `stage:${providerId}`;
  const uiMode = stageKeyUiState.get(providerId) || null;

  if (status.source === "oauth") {
    const hint = document.createElement("p");
    hint.className = "hint";
    hint.textContent = "Manage this in Accounts.";
    slotEl.appendChild(hint);
  } else if (status.source === "env") {
    const hint = document.createElement("p");
    hint.className = "hint";
    hint.textContent = `Set by ${meta.envVar}. Change it where you set environment variables.`;
    slotEl.appendChild(hint);
  } else if (status.source === "file") {
    if (uiMode === "replace") {
      slotEl.appendChild(
        buildPasswordKeyRow(providerId, scopeKey, {
          showCancel: true,
          autoFocus: true,
          onCancel: () => {
            stageKeyUiState.delete(providerId);
            keyInlineErrors.delete(scopeKey);
            renderCascadedKeyControls(true);
          },
        }),
      );
    } else if (uiMode === "confirm-remove") {
      slotEl.appendChild(buildRemoveConfirmRow(providerId, scopeKey, stageKeyUiState));
    } else {
      const row = document.createElement("p");
      row.className = "hint key-inline-hint";
      row.appendChild(document.createTextNode("Saved. "));

      const replaceBtn = document.createElement("button");
      replaceBtn.type = "button";
      replaceBtn.className = "btn-link";
      replaceBtn.textContent = "Replace";
      replaceBtn.addEventListener("click", () => {
        stageKeyUiState.set(providerId, "replace");
        keyInlineErrors.delete(scopeKey);
        renderCascadedKeyControls(true);
      });

      const sep = document.createElement("span");
      sep.textContent = "·";

      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      removeBtn.className = "btn-link btn-link-danger";
      removeBtn.textContent = "Remove";
      removeBtn.addEventListener("click", () => {
        stageKeyUiState.set(providerId, "confirm-remove");
        keyInlineErrors.delete(scopeKey);
        renderCascadedKeyControls(true);
      });

      row.appendChild(replaceBtn);
      row.appendChild(sep);
      row.appendChild(removeBtn);
      slotEl.appendChild(row);
    }
  } else {
    if (providerId === "xai") {
      const xaiRow = document.createElement("div");
      xaiRow.className = "key-xai-signin-row";
      const signinBtn = document.createElement("button");
      signinBtn.type = "button";
      signinBtn.textContent = "Sign in with xAI";
      signinBtn.addEventListener("click", focusXaiAccountCard);
      const orText = document.createElement("span");
      orText.className = "hint";
      orText.textContent = "or paste a key";
      xaiRow.appendChild(signinBtn);
      xaiRow.appendChild(orText);
      slotEl.appendChild(xaiRow);
    }

    slotEl.appendChild(buildPasswordKeyRow(providerId, scopeKey));

    const hint = document.createElement("p");
    hint.className = "hint";
    hint.textContent = `Saved in Softwake's state folder, readable only by you. Or set ${meta.envVar}.`;
    slotEl.appendChild(hint);
  }

  const errMsg = keyInlineErrors.get(scopeKey);
  if (errMsg) {
    const errEl = document.createElement("p");
    errEl.className = "inline-error";
    errEl.textContent = errMsg;
    slotEl.appendChild(errEl);
  }
}

function renderCascadedKeyControls(force = false) {
  const sttProv = cascadedSttProvider.value;
  const llmProv = cascadedLlmProvider.value;
  const ttsProv = cascadedTtsProvider.value;

  setStageBadge(cascadedSttBadge, sttProv);
  setStageBadge(cascadedLlmBadge, llmProv);
  setStageBadge(cascadedTtsBadge, ttsProv);

  const signature = JSON.stringify({
    sttProv,
    llmProv,
    ttsProv,
    statuses: providerKeyStatuses,
    ui: Array.from(stageKeyUiState.entries()),
    errs: Array.from(keyInlineErrors.entries()).filter(([k]) => k.startsWith("stage:")),
  });
  if (!force && signature === lastStageKeySignature) {
    return;
  }
  lastStageKeySignature = signature;

  const seenKeyProviders = new Set();
  const stageSlots = [
    { slot: cascadedSttKeySlot, prov: sttProv },
    { slot: cascadedLlmKeySlot, prov: llmProv },
    { slot: cascadedTtsKeySlot, prov: ttsProv },
  ];

  for (const item of stageSlots) {
    const keyProv = requiredKeyForStageProvider(item.prov);
    if (!keyProv) {
      item.slot.textContent = "";
      item.slot.hidden = true;
      continue;
    }
    const alreadyShown = seenKeyProviders.has(keyProv);
    seenKeyProviders.add(keyProv);
    renderInlineKeySlot(item.slot, keyProv, alreadyShown);
  }
}

function renderAllApiKeysList(force = false) {
  const configuredCount = providerKeyStatuses.filter((item) => item.configured).length;
  allApiKeysSummary.textContent = `${configuredCount} of ${PROVIDER_KEYS_META.length} set`;

  const activeNeeded = new Set(
    [
      requiredKeyForStageProvider(cascadedSttProvider.value),
      requiredKeyForStageProvider(cascadedLlmProvider.value),
      requiredKeyForStageProvider(cascadedTtsProvider.value),
    ].filter(Boolean),
  );

  const signature = JSON.stringify({
    statuses: providerKeyStatuses,
    active: Array.from(activeNeeded),
    ui: Array.from(allKeysUiState.entries()),
    errs: Array.from(keyInlineErrors.entries()).filter(([k]) => k.startsWith("all:")),
  });
  if (!force && signature === lastAllKeysSignature) {
    return;
  }
  lastAllKeysSignature = signature;

  allApiKeysList.textContent = "";

  for (const meta of PROVIDER_KEYS_META) {
    const status = getProviderKeyStatus(meta.id);
    const scopeKey = `all:${meta.id}`;
    const uiMode = allKeysUiState.get(meta.id) || null;

    const row = document.createElement("div");
    row.className = "all-keys-row";

    const head = document.createElement("div");
    head.className = "all-keys-row-head";

    const name = document.createElement("span");
    name.className = "all-keys-row-name";
    name.textContent = meta.name;

    const right = document.createElement("div");
    right.className = "all-keys-row-right";

    const badge = document.createElement("span");
    if (status.source === "oauth") {
      badge.className = "badge badge-ok";
      badge.textContent = "Signed in";
    } else if (status.source === "file") {
      badge.className = "badge badge-ok";
      badge.textContent = "Key saved";
    } else if (status.source === "env") {
      badge.className = "badge badge-ok";
      badge.textContent = "From environment";
    } else if (activeNeeded.has(meta.id)) {
      badge.className = "badge badge-warn";
      badge.textContent = "Needs a key";
    } else {
      badge.className = "badge badge-muted";
      badge.textContent = "Not set";
    }
    right.appendChild(badge);

    if (status.source === "none" && uiMode !== "add") {
      const addBtn = document.createElement("button");
      addBtn.type = "button";
      addBtn.className = "btn-link";
      addBtn.textContent = "Add";
      addBtn.addEventListener("click", () => {
        allKeysUiState.set(meta.id, "add");
        keyInlineErrors.delete(scopeKey);
        renderAllApiKeysList(true);
      });
      right.appendChild(addBtn);
    } else if (status.source === "file" && uiMode === null) {
      const replaceBtn = document.createElement("button");
      replaceBtn.type = "button";
      replaceBtn.className = "btn-link";
      replaceBtn.textContent = "Replace";
      replaceBtn.addEventListener("click", () => {
        allKeysUiState.set(meta.id, "replace");
        keyInlineErrors.delete(scopeKey);
        renderAllApiKeysList(true);
      });
      const sep = document.createElement("span");
      sep.className = "hint";
      sep.textContent = "·";
      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      removeBtn.className = "btn-link btn-link-danger";
      removeBtn.textContent = "Remove";
      removeBtn.addEventListener("click", () => {
        allKeysUiState.set(meta.id, "confirm-remove");
        keyInlineErrors.delete(scopeKey);
        renderAllApiKeysList(true);
      });
      right.appendChild(replaceBtn);
      right.appendChild(sep);
      right.appendChild(removeBtn);
    }

    head.appendChild(name);
    head.appendChild(right);
    row.appendChild(head);

    if (meta.extraHint) {
      const extraHint = document.createElement("p");
      extraHint.className = "hint";
      extraHint.textContent = meta.extraHint;
      row.appendChild(extraHint);
    }

    if (status.source === "oauth") {
      const hint = document.createElement("p");
      hint.className = "hint";
      hint.textContent = "Manage this in xAI account below.";
      row.appendChild(hint);
    } else if (status.source === "env") {
      const hint = document.createElement("p");
      hint.className = "hint";
      hint.textContent = `Set by ${meta.envVar}. Change it where you set environment variables.`;
      row.appendChild(hint);
    } else if (uiMode === "add" || uiMode === "replace") {
      if (meta.id === "xai" && status.source === "none") {
        const xaiRow = document.createElement("div");
        xaiRow.className = "key-xai-signin-row";
        const signinBtn = document.createElement("button");
        signinBtn.type = "button";
        signinBtn.textContent = "Sign in with xAI";
        signinBtn.addEventListener("click", focusXaiAccountCard);
        const orText = document.createElement("span");
        orText.className = "hint";
        orText.textContent = "or paste a key";
        xaiRow.appendChild(signinBtn);
        xaiRow.appendChild(orText);
        row.appendChild(xaiRow);
      }
      row.appendChild(
        buildPasswordKeyRow(meta.id, scopeKey, {
          showCancel: true,
          autoFocus: true,
          onCancel: () => {
            allKeysUiState.delete(meta.id);
            keyInlineErrors.delete(scopeKey);
            renderAllApiKeysList(true);
          },
        }),
      );
      const hint = document.createElement("p");
      hint.className = "hint";
      hint.textContent = `Saved in Softwake's state folder, readable only by you. Or set ${meta.envVar}.`;
      row.appendChild(hint);
    } else if (uiMode === "confirm-remove") {
      row.appendChild(buildRemoveConfirmRow(meta.id, scopeKey, allKeysUiState));
    }

    const errMsg = keyInlineErrors.get(scopeKey);
    if (errMsg) {
      const errEl = document.createElement("p");
      errEl.className = "inline-error";
      errEl.textContent = errMsg;
      row.appendChild(errEl);
    }

    allApiKeysList.appendChild(row);
  }
}

function saveCurrentStageFieldsToCache(stage, provider) {
  if (!provider) return;
  if (stage === "stt") {
    stageFieldCache.stt[provider] = {
      model: cascadedSttModel.value,
      baseUrl: cascadedSttBaseUrl.value,
    };
  } else if (stage === "llm") {
    stageFieldCache.llm[provider] = {
      model: cascadedLlmModel.value,
      baseUrl: cascadedLlmBaseUrl.value,
    };
  } else if (stage === "tts") {
    stageFieldCache.tts[provider] = {
      voice: cascadedTtsVoice.value,
      model: cascadedTtsModel.value,
      baseUrl: cascadedTtsBaseUrl.value,
    };
  }
}

function restoreStageFieldsFromCache(stage, provider) {
  const cached = stageFieldCache[stage][provider];
  if (stage === "stt") {
    cascadedSttModel.value = cached?.model || "";
    cascadedSttBaseUrl.value = cached?.baseUrl || "";
  } else if (stage === "llm") {
    cascadedLlmModel.value = cached?.model || "";
    cascadedLlmBaseUrl.value = cached?.baseUrl || "";
  } else if (stage === "tts") {
    cascadedTtsVoice.value = cached?.voice || "";
    cascadedTtsModel.value = cached?.model || "";
    cascadedTtsBaseUrl.value = cached?.baseUrl || "";
  }
}

function switchStageProvider(stage, nextProvider) {
  const prevProvider = activeStageProviders[stage];
  if (prevProvider === nextProvider) return;
  saveCurrentStageFieldsToCache(stage, prevProvider);
  activeStageProviders[stage] = nextProvider;
  if (stage === "stt") {
    cascadedSttProvider.value = nextProvider;
  } else if (stage === "llm") {
    cascadedLlmProvider.value = nextProvider;
  } else if (stage === "tts") {
    cascadedTtsProvider.value = nextProvider;
  }
  restoreStageFieldsFromCache(stage, nextProvider);
}

function detectCascadedPreset() {
  const stt = cascadedSttProvider.value;
  const llm = cascadedLlmProvider.value;
  const tts = cascadedTtsProvider.value;
  if (
    stt === CASCADED_PRESETS.hybrid.stt_provider &&
    llm === CASCADED_PRESETS.hybrid.llm_provider &&
    tts === CASCADED_PRESETS.hybrid.tts_provider
  ) {
    return "hybrid";
  }
  if (
    stt === CASCADED_PRESETS.cloud_fast.stt_provider &&
    llm === CASCADED_PRESETS.cloud_fast.llm_provider &&
    tts === CASCADED_PRESETS.cloud_fast.tts_provider
  ) {
    return "cloud_fast";
  }
  return "custom";
}

function positionStageBaseUrlField({
  openSlot,
  advancedDetails,
  advancedBody,
  urlField,
  urlInput,
  openVisible,
  required,
  placeholder,
}) {
  urlInput.placeholder = placeholder;
  urlInput.required = Boolean(required);
  if (openVisible) {
    if (urlField.parentElement !== openSlot) {
      openSlot.appendChild(urlField);
    }
    openSlot.hidden = false;
    advancedDetails.hidden = true;
  } else {
    if (urlField.parentElement !== advancedBody) {
      advancedBody.appendChild(urlField);
    }
    openSlot.hidden = true;
    advancedDetails.hidden = false;
  }
}

function updateCascadedStageLayout() {
  const sttProv = cascadedSttProvider.value;
  const llmProv = cascadedLlmProvider.value;
  const ttsProv = cascadedTtsProvider.value;

  // Listen progressive disclosure
  const sttIsLocal = sttProv === "local-moonshine";
  cascadedSttExtra.hidden = sttIsLocal;
  if (!sttIsLocal) {
    const ph = STT_PLACEHOLDERS[sttProv] || STT_PLACEHOLDERS["custom-openai"];
    cascadedSttModel.placeholder = ph.model;
    positionStageBaseUrlField({
      openSlot: cascadedSttUrlOpen,
      advancedDetails: cascadedSttAdvanced,
      advancedBody: cascadedSttAdvancedBody,
      urlField: cascadedSttUrlField,
      urlInput: cascadedSttBaseUrl,
      openVisible: sttProv === "custom-openai",
      required: sttProv === "custom-openai",
      placeholder: ph.baseUrl,
    });
  }

  // Think progressive disclosure (Model always shown)
  cascadedLlmExtra.hidden = false;
  const llmPh = LLM_PLACEHOLDERS[llmProv] || LLM_PLACEHOLDERS.xai;
  cascadedLlmModel.placeholder = llmPh.model;
  positionStageBaseUrlField({
    openSlot: cascadedLlmUrlOpen,
    advancedDetails: cascadedLlmAdvanced,
    advancedBody: cascadedLlmAdvancedBody,
    urlField: cascadedLlmUrlField,
    urlInput: cascadedLlmBaseUrl,
    openVisible: llmProv === "custom-openai" || llmProv === "local-llama",
    required: llmProv === "custom-openai",
    placeholder: llmPh.baseUrl,
  });

  // Speak progressive disclosure (xAI /v1/tts uses voice_id only, no model field)
  const ttsIsLocal = ttsProv === "local-kokoro";
  const ttsHasModel = ttsProv !== "xai";
  cascadedTtsExtra.hidden = ttsIsLocal;
  cascadedTtsModelField.hidden = !ttsHasModel;
  cascadedTtsVoiceModelGrid.classList.toggle("is-single", !ttsHasModel);
  if (!ttsIsLocal) {
    const ph = TTS_PLACEHOLDERS[ttsProv] || TTS_PLACEHOLDERS["custom-openai"];
    cascadedTtsVoice.placeholder = ph.voice;
    cascadedTtsModel.placeholder = ph.model;
    positionStageBaseUrlField({
      openSlot: cascadedTtsUrlOpen,
      advancedDetails: cascadedTtsAdvanced,
      advancedBody: cascadedTtsAdvancedBody,
      urlField: cascadedTtsUrlField,
      urlInput: cascadedTtsBaseUrl,
      openVisible: ttsProv === "custom-openai",
      required: ttsProv === "custom-openai",
      placeholder: ph.baseUrl,
    });
  }

  // Preset buttons & hint
  const preset = detectCascadedPreset();
  btnPresetHybrid.classList.toggle("is-active", preset === "hybrid");
  btnPresetCloudFast.classList.toggle("is-active", preset === "cloud_fast");
  btnPresetCustom.classList.toggle("is-active", preset === "custom");
  btnPresetHybrid.setAttribute("aria-pressed", String(preset === "hybrid"));
  btnPresetCloudFast.setAttribute("aria-pressed", String(preset === "cloud_fast"));
  btnPresetCustom.setAttribute("aria-pressed", String(preset === "custom"));
  cascadedPresetHint.textContent =
    CASCADED_PRESET_HINTS[preset] || CASCADED_PRESET_HINTS.hybrid;

  renderCascadedKeyControls();
  renderAllApiKeysList();
}

function updateBackendUiState() {
  const engine = backendSelect.value || "local";
  const isXaiS2s = engine === "xai-s2s";
  const isCascaded = engine === "cascaded";

  xaiVoiceField.hidden = !isXaiS2s;
  backendFieldGrid.classList.toggle("is-single", !isXaiS2s);
  backendDesc.textContent = BACKEND_DESCRIPTIONS[engine] || BACKEND_DESCRIPTIONS.local;
  cascadedFields.hidden = !isCascaded;
  thinkingBargeInGroup.hidden = !isCascaded;

  if (isCascaded) {
    updateCascadedStageLayout();
  }
}

function applyCascadedToInputs(settings) {
  const cfg = { ...DEFAULT_CASCADED, ...(settings || {}) };
  cascadedSttProvider.value = cfg.stt_provider || DEFAULT_CASCADED.stt_provider;
  cascadedSttModel.value = typeof cfg.stt_model === "string" ? cfg.stt_model : "";
  cascadedSttBaseUrl.value =
    typeof cfg.stt_base_url === "string" ? cfg.stt_base_url : "";

  cascadedLlmProvider.value = cfg.llm_provider || DEFAULT_CASCADED.llm_provider;
  cascadedLlmModel.value = typeof cfg.llm_model === "string" ? cfg.llm_model : "";
  cascadedLlmBaseUrl.value =
    typeof cfg.llm_base_url === "string" ? cfg.llm_base_url : "";

  cascadedTtsProvider.value = cfg.tts_provider || DEFAULT_CASCADED.tts_provider;
  cascadedTtsVoice.value = typeof cfg.tts_voice === "string" ? cfg.tts_voice : "";
  cascadedTtsModel.value = typeof cfg.tts_model === "string" ? cfg.tts_model : "";
  cascadedTtsBaseUrl.value =
    typeof cfg.tts_base_url === "string" ? cfg.tts_base_url : "";

  activeStageProviders = {
    stt: cascadedSttProvider.value,
    llm: cascadedLlmProvider.value,
    tts: cascadedTtsProvider.value,
  };
  saveCurrentStageFieldsToCache("stt", activeStageProviders.stt);
  saveCurrentStageFieldsToCache("llm", activeStageProviders.llm);
  saveCurrentStageFieldsToCache("tts", activeStageProviders.tts);

  if (!thinkingBargeInDirty) {
    cascadedThinkingBargeIn.checked =
      typeof cfg.allow_thinking_barge_in === "boolean"
        ? cfg.allow_thinking_barge_in
        : true;
  }

  updateCascadedStageLayout();
}

function syncCascadedFromDaemon(settings) {
  if (!settings) return;
  persistedCascaded = { ...DEFAULT_CASCADED, ...settings };
  if (!thinkingBargeInDirty && typeof settings.allow_thinking_barge_in === "boolean") {
    cascadedThinkingBargeIn.checked = settings.allow_thinking_barge_in;
  }
  if (!cascadedDirty) {
    applyCascadedToInputs(persistedCascaded);
  }
}

function trimOrNull(value) {
  const trimmed = String(value || "").trim();
  return trimmed.length > 0 ? trimmed : null;
}

function buildCascadedPayload() {
  const sttProv = cascadedSttProvider.value;
  const llmProv = cascadedLlmProvider.value;
  const ttsProv = cascadedTtsProvider.value;

  const sttIsLocal = sttProv === "local-moonshine";
  const ttsIsLocal = ttsProv === "local-kokoro";
  const ttsHasModel = ttsProv !== "xai";

  return {
    stt_provider: sttProv,
    stt_model: sttIsLocal ? null : trimOrNull(cascadedSttModel.value),
    stt_base_url: sttIsLocal ? null : trimOrNull(cascadedSttBaseUrl.value),
    stt_language: persistedCascaded.stt_language ?? null,
    llm_provider: llmProv,
    llm_model: trimOrNull(cascadedLlmModel.value),
    llm_base_url: trimOrNull(cascadedLlmBaseUrl.value),
    tts_provider: ttsProv,
    tts_model: ttsIsLocal || !ttsHasModel ? null : trimOrNull(cascadedTtsModel.value),
    tts_voice: ttsIsLocal ? null : trimOrNull(cascadedTtsVoice.value),
    tts_base_url: ttsIsLocal ? null : trimOrNull(cascadedTtsBaseUrl.value),
    allow_thinking_barge_in: cascadedThinkingBargeIn.checked,
  };
}

function validateCascadedBeforeApply(payload) {
  const stages = [
    {
      label: "Listen",
      provider: payload.stt_provider,
      baseUrl: payload.stt_base_url,
      localFallback: "Local",
    },
    {
      label: "Think",
      provider: payload.llm_provider,
      baseUrl: payload.llm_base_url,
      localFallback: "Local (llama-server)",
    },
    {
      label: "Speak",
      provider: payload.tts_provider,
      baseUrl: payload.tts_base_url,
      localFallback: "Local",
    },
  ];

  for (const stage of stages) {
    if (stage.provider === "custom-openai" && !stage.baseUrl) {
      return `${stage.label} needs a base URL for Custom OpenAI-compatible. Enter one above, or switch ${stage.label} to ${stage.localFallback}.`;
    }
    const keyProv = requiredKeyForStageProvider(stage.provider);
    if (!keyProv) continue;
    const status = getProviderKeyStatus(keyProv);
    if (!status.configured) {
      const meta = PROVIDER_META_BY_ID[keyProv];
      if (keyProv === "xai") {
        return `${stage.label} needs ${meta.article} ${meta.name} key (or xAI sign-in). Paste one above, or switch ${stage.label} to ${stage.localFallback}.`;
      }
      return `${stage.label} needs ${meta.article} ${meta.name} key. Paste one above, or switch ${stage.label} to ${stage.localFallback}.`;
    }
  }
  return null;
}

function updateGeminiStatusHint(configured) {
  if (typeof configured === "boolean") {
    currentGeminiConfigured = configured;
  }
  const geminiStatus = getProviderKeyStatus("gemini");
  if (geminiStatus.source === "file") {
    toolsVisionGeminiStatus.textContent =
      "Google Gemini key saved (shared with Voice and Screen vision).";
  } else if (geminiStatus.source === "env" || currentGeminiConfigured) {
    toolsVisionGeminiStatus.textContent = "Set from GEMINI_API_KEY in your environment.";
  } else {
    toolsVisionGeminiStatus.textContent =
      "Needs a Google Gemini key. Add one under Accounts, or set GEMINI_API_KEY.";
  }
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
      markToolsPanelDirty();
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

function applyToolsFieldsToInputs(tools) {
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
}

function applyShellFieldsToInputs(tools) {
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
}

function applyToolsToInputs(tools) {
  applyToolsFieldsToInputs(tools);
  applyShellFieldsToInputs(tools);
  updateToolsUiState();
}

function syncToolsFromDaemon(tools) {
  if (!tools) return;
  lastAppliedTools = {
    ...DEFAULT_TOOLS,
    ...tools,
    per_tool_overrides:
      tools.per_tool_overrides && typeof tools.per_tool_overrides === "object"
        ? { ...tools.per_tool_overrides }
        : {},
    mcp_servers: Array.isArray(tools.mcp_servers)
      ? tools.mcp_servers.map((srv) => ({ ...srv }))
      : [],
  };
  if (typeof tools.vision_gemini_configured === "boolean") {
    updateGeminiStatusHint(tools.vision_gemini_configured);
  }
  persistedShellEnabled = Boolean(tools.shell_enabled);
  persistedShellMode = persistedShellEnabled
    ? normalizeShellMode(tools.shell_mode)
    : "ask";
  updateNavShellBadge();

  if (!toolsDirty) {
    dirtyOverrideTools.clear();
    applyToolsToInputs(lastAppliedTools);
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
  const st = status.state || "sleep";
  statePill.textContent = st;
  statePill.className = `pill pill-${st}`;
  renderPhase(status.turn_phase);

  const backend = status.backend || "local";
  const voice = status.xai_voice || "eve";
  if (backend === "cascaded") {
    backendValue.textContent = "Cascaded";
  } else if (backend === "xai-s2s") {
    backendValue.textContent = `xai-s2s (${voice})`;
  } else {
    backendValue.textContent = "local";
  }

  if (!backendDirty) {
    backendSelect.value =
      backend === "cascaded" || backend === "xai-s2s" ? backend : "local";
    if (["eve", "ara", "rex", "sal", "leo"].includes(voice)) {
      xaiVoiceSelect.value = voice;
    }
    updateBackendUiState();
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

  // State-aware header quick action buttons
  btnWake.hidden = st !== "sleep";
  btnWake.disabled = st !== "sleep";
  btnSleep.hidden = st !== "awake";
  btnSleep.disabled = st !== "awake";
  btnResume.hidden = st !== "hibernate";
  btnResume.disabled = st !== "hibernate";
  btnHibernate.hidden = st === "hibernate";
  btnHibernate.disabled = st === "hibernate";

  const muted = Boolean(status.mic_muted);
  btnMute.textContent = muted ? "Unmute mic" : "Mute mic";
  btnMute.setAttribute("aria-pressed", String(muted));
  btnMute.classList.toggle("is-muted", muted);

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
  if (status.cascaded_settings) {
    syncCascadedFromDaemon(status.cascaded_settings);
  }
  if (Array.isArray(status.provider_keys)) {
    syncProviderKeysFromDaemon(status.provider_keys);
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
    xaiAuthDetail.hidden = false;
    btnXaiSignout.disabled = false;
  } else if (auth.source === "api_key") {
    xaiAuthBadge.textContent = "Signed in (XAI_API_KEY)";
    xaiAuthBadge.className = "badge badge-ok";
    xaiAuthDetail.textContent =
      "Authenticated via XAI_API_KEY environment variable.";
    xaiAuthDetail.hidden = false;
    btnXaiSignout.disabled = true;
  } else {
    xaiAuthBadge.textContent = "Not signed in";
    xaiAuthBadge.className = "badge badge-muted";
    xaiAuthDetail.textContent = "";
    xaiAuthDetail.hidden = true;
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

// Left-nav tab clicks & vertical keyboard navigation
for (const key of SECTION_ORDER) {
  SECTION_UI[key].tab.addEventListener("click", () => {
    setActiveSection(key, { focusTab: false });
  });
}

navTablist.addEventListener("keydown", (e) => {
  const currentIdx = SECTION_ORDER.indexOf(activeSection);
  if (e.key === "ArrowDown") {
    e.preventDefault();
    const next = SECTION_ORDER[(currentIdx + 1) % SECTION_ORDER.length];
    setActiveSection(next, { focusTab: true });
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    const prev =
      SECTION_ORDER[(currentIdx - 1 + SECTION_ORDER.length) % SECTION_ORDER.length];
    setActiveSection(prev, { focusTab: true });
  } else if (e.key === "Home") {
    e.preventDefault();
    setActiveSection(SECTION_ORDER[0], { focusTab: true });
  } else if (e.key === "End") {
    e.preventDefault();
    setActiveSection(SECTION_ORDER[SECTION_ORDER.length - 1], { focusTab: true });
  }
});

// Immediate header actions (never touch dirty flags or Apply bar)
btnWake.addEventListener("click", () => runCommand("wake"));
btnSleep.addEventListener("click", () => runCommand("sleep"));
btnHibernate.addEventListener("click", () => runCommand("hibernate"));
btnResume.addEventListener("click", () => runCommand("resume"));
btnMute.addEventListener("click", () =>
  runCommand("set_mic_mute", { muted: !(lastStatus && lastStatus.mic_muted) }),
);

// Immediate Status actions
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

// Voice dirty tracking
function markBackendDirty() {
  backendDirty = true;
  clearApplyTransient();
  clearInlineFeedback(backendOk, backendError, "backend");
  updateDirtyAndApplyBar();
}

function markCascadedDirty() {
  backendDirty = true;
  cascadedDirty = true;
  clearApplyTransient();
  clearInlineFeedback(backendOk, backendError, "backend");
  updateDirtyAndApplyBar();
}

backendSelect.addEventListener("change", () => {
  markBackendDirty();
  updateBackendUiState();
});
xaiVoiceSelect.addEventListener("change", markBackendDirty);

btnPresetHybrid.addEventListener("click", () => {
  switchStageProvider("stt", CASCADED_PRESETS.hybrid.stt_provider);
  switchStageProvider("llm", CASCADED_PRESETS.hybrid.llm_provider);
  switchStageProvider("tts", CASCADED_PRESETS.hybrid.tts_provider);
  markCascadedDirty();
  updateCascadedStageLayout();
});

btnPresetCloudFast.addEventListener("click", () => {
  switchStageProvider("stt", CASCADED_PRESETS.cloud_fast.stt_provider);
  switchStageProvider("llm", CASCADED_PRESETS.cloud_fast.llm_provider);
  switchStageProvider("tts", CASCADED_PRESETS.cloud_fast.tts_provider);
  markCascadedDirty();
  updateCascadedStageLayout();
});

btnPresetCustom.addEventListener("click", () => {
  // Custom activates automatically on divergence; clicking Custom leaves values unchanged.
});

cascadedSttProvider.addEventListener("change", () => {
  switchStageProvider("stt", cascadedSttProvider.value);
  markCascadedDirty();
  updateCascadedStageLayout();
});
cascadedLlmProvider.addEventListener("change", () => {
  switchStageProvider("llm", cascadedLlmProvider.value);
  markCascadedDirty();
  updateCascadedStageLayout();
});
cascadedTtsProvider.addEventListener("change", () => {
  switchStageProvider("tts", cascadedTtsProvider.value);
  markCascadedDirty();
  updateCascadedStageLayout();
});

for (const [stage, el] of [
  ["stt", cascadedSttModel],
  ["stt", cascadedSttBaseUrl],
  ["llm", cascadedLlmModel],
  ["llm", cascadedLlmBaseUrl],
  ["tts", cascadedTtsVoice],
  ["tts", cascadedTtsModel],
  ["tts", cascadedTtsBaseUrl],
]) {
  el.addEventListener("input", () => {
    saveCurrentStageFieldsToCache(stage, activeStageProviders[stage]);
    markCascadedDirty();
  });
}

// Listening dirty tracking
function markBargeInDirty() {
  bargeInDirty = true;
  clearApplyTransient();
  updateBargeInReadouts();
  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
  updateDirtyAndApplyBar();
}

bargeInEnabled.addEventListener("change", markBargeInDirty);
bargeInRms.addEventListener("input", markBargeInDirty);
bargeInMs.addEventListener("input", markBargeInDirty);
bargeInThreshold.addEventListener("input", markBargeInDirty);
cascadedThinkingBargeIn.addEventListener("change", () => {
  thinkingBargeInDirty = true;
  clearApplyTransient();
  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
  updateDirtyAndApplyBar();
});

btnResetBargeIn.addEventListener("click", () => {
  applyBargeInToInputs(DEFAULT_BARGE_IN);
  bargeInDirty = true;
  if (backendSelect.value === "cascaded") {
    cascadedThinkingBargeIn.checked = DEFAULT_CASCADED.allow_thinking_barge_in;
    thinkingBargeInDirty = true;
  }
  clearApplyTransient();
  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
  updateDirtyAndApplyBar();
});

function markPhrasesDirty() {
  phrasesDirty = true;
  clearApplyTransient();
  clearInlineFeedback(phrasesOk, phrasesError, "phrases");
  updateDirtyAndApplyBar();
}

phrasesWake.addEventListener("input", markPhrasesDirty);
phrasesSleep.addEventListener("input", markPhrasesDirty);
phrasesHibernate.addEventListener("input", markPhrasesDirty);

btnResetPhrases.addEventListener("click", () => {
  applyPhrasesToInputs(DEFAULT_PHRASES);
  markPhrasesDirty();
});

// Tools & Shell dirty tracking (both persist via set_tools_settings)
function markToolsPanelDirty() {
  toolsDirty = true;
  toolsPanelDirty = true;
  clearApplyTransient();
  updateToolsUiState();
  clearInlineFeedback(toolsOk, toolsError, "tools");
  updateDirtyAndApplyBar();
}

function markShellPanelDirty() {
  toolsDirty = true;
  shellPanelDirty = true;
  clearApplyTransient();
  updateToolsUiState();
  clearInlineFeedback(shellOk, shellError, "shell");
  updateDirtyAndApplyBar();
}

toolsEnabled.addEventListener("change", markToolsPanelDirty);
toolsConfirmTimeout.addEventListener("input", markToolsPanelDirty);
toolsAllowAll.addEventListener("change", markToolsPanelDirty);
toolsScreenCapture.addEventListener("change", markToolsPanelDirty);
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
  markToolsPanelDirty();
});
toolsVisionXaiModel.addEventListener("input", markToolsPanelDirty);
toolsVisionGeminiModel.addEventListener("input", markToolsPanelDirty);
toolsVisionLocalEndpoint.addEventListener("input", markToolsPanelDirty);
toolsVisionLocalModel.addEventListener("input", markToolsPanelDirty);
toolsOrcaEnabled.addEventListener("change", markToolsPanelDirty);
toolsOrcaEnv.addEventListener("input", markToolsPanelDirty);

btnToolsReset.addEventListener("click", () => {
  dirtyOverrideTools.clear();
  applyToolsFieldsToInputs({
    ...DEFAULT_TOOLS,
    vision_gemini_configured: currentGeminiConfigured,
    mcp_servers: currentMcpServers,
  });
  markToolsPanelDirty();
});

toolsShellEnabled.addEventListener("change", () => {
  if (!toolsShellEnabled.checked) {
    selectedShellMode = "ask";
  }
  markShellPanelDirty();
});
toolsResetYoloOnSleep.addEventListener("change", markShellPanelDirty);
toolsShellTimeout.addEventListener("input", markShellPanelDirty);

for (const btn of [btnShellModeAsk, btnShellModeTaint, btnShellModeFull]) {
  btn.addEventListener("click", () => {
    if (!toolsShellEnabled.checked) return;
    selectedShellMode = normalizeShellMode(btn.dataset.shellMode);
    markShellPanelDirty();
  });
}

btnShellReset.addEventListener("click", () => {
  applyShellFieldsToInputs(DEFAULT_TOOLS);
  markShellPanelDirty();
});

// 2-step Full YOLO dialog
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

// Unified Discard & Sequential Apply
function discardAllChanges() {
  clearApplyTransient();
  backendDirty = false;
  cascadedDirty = false;
  thinkingBargeInDirty = false;
  bargeInDirty = false;
  phrasesDirty = false;
  toolsDirty = false;
  toolsPanelDirty = false;
  shellPanelDirty = false;
  dirtyOverrideTools.clear();

  clearInlineFeedback(backendOk, backendError, "backend");
  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
  clearInlineFeedback(phrasesOk, phrasesError, "phrases");
  clearInlineFeedback(toolsOk, toolsError, "tools");
  clearInlineFeedback(shellOk, shellError, "shell");

  const backend = lastStatus?.backend || "local";
  const voice = lastStatus?.xai_voice || "eve";
  backendSelect.value =
    backend === "cascaded" || backend === "xai-s2s" ? backend : "local";
  if (["eve", "ara", "rex", "sal", "leo"].includes(voice)) {
    xaiVoiceSelect.value = voice;
  }
  applyCascadedToInputs(persistedCascaded);
  updateBackendUiState();

  applyBargeInToInputs(lastAppliedBargeIn);
  applyPhrasesToInputs(lastAppliedPhrases);
  applyToolsToInputs(lastAppliedTools);
  updateDirtyAndApplyBar();
}

function buildToolsPayload() {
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

  return {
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
}

async function applyToolsGroup() {
  const payload = buildToolsPayload();
  const status = await invoke("set_tools_settings", { tools: payload });
  toolsDirty = false;
  toolsPanelDirty = false;
  shellPanelDirty = false;
  dirtyOverrideTools.clear();
  persistedShellEnabled = payload.shell_enabled;
  persistedShellMode = payload.shell_mode;
  updateNavShellBadge();
  clearInlineFeedback(toolsOk, toolsError, "tools");
  clearInlineFeedback(shellOk, shellError, "shell");
  renderStatus(status);
}

async function applyVoiceGroup() {
  const backend = backendSelect.value;
  let thinkingSavedByVoice = false;
  if (backend === "cascaded") {
    await refreshProviderKeyStatuses();
    const cascadedPayload = buildCascadedPayload();
    const precheckErr = validateCascadedBeforeApply(cascadedPayload);
    if (precheckErr) {
      throw new Error(precheckErr);
    }
    const wasCascaded = (lastStatus?.backend || "local") === "cascaded";
    const prevCascaded = { ...persistedCascaded };
    await invoke("set_cascaded_settings", { settings: cascadedPayload });
    let status;
    try {
      status = await invoke("set_backend", { backend: "cascaded", voice: null });
    } catch (backendErr) {
      if (!wasCascaded) {
        try {
          await invoke("set_cascaded_settings", { settings: prevCascaded });
          persistedCascaded = { ...prevCascaded };
        } catch {
          // Best-effort rollback only; surface the original set_backend error.
        }
      }
      throw backendErr;
    }
    backendDirty = false;
    cascadedDirty = false;
    thinkingBargeInDirty = false;
    thinkingSavedByVoice = true;
    clearInlineFeedback(backendOk, backendError, "backend");
    renderStatus(status);
  } else {
    const voice = backend === "xai-s2s" ? xaiVoiceSelect.value : null;
    const status = await invoke("set_backend", { backend, voice });
    backendDirty = false;
    cascadedDirty = false;
    clearInlineFeedback(backendOk, backendError, "backend");
    renderStatus(status);
    applyCascadedToInputs(status?.cascaded_settings || persistedCascaded);
  }
  return thinkingSavedByVoice;
}

async function applyBargeInGroup(thinkingAlreadySaved) {
  let latestStatus = null;
  if (bargeInDirty) {
    const payload = {
      enabled: bargeInEnabled.checked,
      hold_ms: Math.round(Number(bargeInMs.value)),
      min_rms: Number(bargeInRms.value),
      vad_threshold: Number(bargeInThreshold.value),
    };
    if (typeof currentAecDelayMs === "number") {
      payload.aec_delay_ms = currentAecDelayMs;
    }
    latestStatus = await invoke("set_barge_in", { bargeIn: payload });
    bargeInDirty = false;
  }

  if (thinkingBargeInDirty && !thinkingAlreadySaved) {
    const nextCascaded = {
      ...persistedCascaded,
      allow_thinking_barge_in: cascadedThinkingBargeIn.checked,
    };
    latestStatus = await invoke("set_cascaded_settings", { settings: nextCascaded });
    thinkingBargeInDirty = false;
  }

  clearInlineFeedback(bargeInOk, bargeInError, "barge-in");
  if (latestStatus) {
    renderStatus(latestStatus);
  }
}

async function applyPhrasesGroup() {
  const payload = {
    wake: parsePhraseLines(phrasesWake.value),
    sleep: parsePhraseLines(phrasesSleep.value),
    hibernate: parsePhraseLines(phrasesHibernate.value),
  };
  const status = await invoke("set_phrases", { phrases: payload });
  phrasesDirty = false;
  clearInlineFeedback(phrasesOk, phrasesError, "phrases");
  renderStatus(status);
}

async function executeApplyAll() {
  if (!invoke || isApplying || !hasAnyDirtyChanges()) return;

  isApplying = true;
  clearApplyTransient();
  updateDirtyAndApplyBar();

  const failures = [];
  let thinkingSavedInVoice = false;

  // 1. set_tools_settings (Tools + Screen vision + Shell)
  if (toolsDirty) {
    const firstToolsSection = toolsPanelDirty ? "tools" : "shell";
    try {
      await applyToolsGroup();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (toolsPanelDirty) {
        showInlineError(toolsOk, toolsError, "tools", msg);
      }
      if (shellPanelDirty) {
        showInlineError(shellOk, shellError, "shell", msg);
      }
      failures.push({ section: firstToolsSection, message: msg });
    }
  }

  // 2. set_cascaded_settings / set_backend (Voice)
  if (backendDirty || cascadedDirty) {
    try {
      thinkingSavedInVoice = await applyVoiceGroup();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      showInlineError(backendOk, backendError, "backend", msg);
      failures.push({ section: "voice", message: msg });
    }
  }

  // 3. set_barge_in (+ set_cascaded_settings if thinkingBargeInDirty and not already sent)
  if (bargeInDirty || (thinkingBargeInDirty && !thinkingSavedInVoice)) {
    try {
      await applyBargeInGroup(thinkingSavedInVoice);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      showInlineError(bargeInOk, bargeInError, "barge-in", msg);
      failures.push({ section: "listening", message: msg });
    }
  }

  // 4. set_phrases (Listening phrases)
  if (phrasesDirty) {
    try {
      await applyPhrasesGroup();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      showInlineError(phrasesOk, phrasesError, "phrases", msg);
      failures.push({ section: "listening", message: msg });
    }
  }

  isApplying = false;

  if (failures.length > 0) {
    applyTransientState = {
      kind: "error",
      section: failures[0].section,
      message: failures[0].message,
    };
    updateDirtyAndApplyBar();
  } else {
    setError(null);
    applyTransientState = { kind: "ok" };
    updateDirtyAndApplyBar();
    applyOkTimer = setTimeout(() => {
      applyOkTimer = null;
      if (applyTransientState?.kind === "ok") {
        applyTransientState = null;
        updateDirtyAndApplyBar();
      }
    }, 2000);
  }
}

function requestApplyChanges() {
  if (isApplying || !hasAnyDirtyChanges()) return;
  const armingFullYolo =
    toolsDirty &&
    toolsShellEnabled.checked &&
    selectedShellMode === "full_yolo" &&
    persistedShellMode !== "full_yolo";
  if (armingFullYolo) {
    openYoloConfirmDialog();
    return;
  }
  executeApplyAll();
}

btnYoloConfirmArm.addEventListener("click", async () => {
  closeYoloConfirmDialog();
  await executeApplyAll();
});

btnApplyChanges.addEventListener("click", requestApplyChanges);
btnDiscardChanges.addEventListener("click", discardAllChanges);
btnApplyJump.addEventListener("click", () => {
  if (applyJumpTarget) {
    setActiveSection(applyJumpTarget, { focusHeading: true, resetScroll: false });
  }
});

// Global keyboard shortcuts (Escape for YOLO dialog, Ctrl/Cmd+S for Apply changes)
window.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !yoloConfirmDialog.hidden) {
    closeYoloConfirmDialog();
    return;
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
    e.preventDefault();
    if (hasAnyDirtyChanges() && !isApplying) {
      requestApplyChanges();
    }
  }
});

// Immediate Accounts xAI OAuth controls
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
  setActiveSection(readSavedSection());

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
      focusSectionFromEvent(e.payload);
    });
    await listen("softwake://xai-auth", (e) => {
      renderXaiAuth(e.payload);
      refreshProviderKeyStatuses();
    });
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
      } else if (ev.event === "cascaded_settings_changed") {
        if (lastStatus && ev.settings) {
          lastStatus = {
            ...lastStatus,
            cascaded_settings: ev.settings,
          };
        }
        if (ev.settings) {
          syncCascadedFromDaemon(ev.settings);
        }
      } else if (ev.event === "provider_keys_changed") {
        if (lastStatus && Array.isArray(ev.statuses)) {
          lastStatus = {
            ...lastStatus,
            provider_keys: ev.statuses,
          };
        }
        if (Array.isArray(ev.statuses)) {
          syncProviderKeysFromDaemon(ev.statuses);
        }
      } else if (ev.event === "error") {
        setError(ev.message);
      }
    });
  }

  updateBackendUiState();
  updateBargeInReadouts();
  updateToolsUiState();
  renderAllApiKeysList();
  updateNavShellBadge();
  updateDirtyAndApplyBar();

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
    await refreshProviderKeyStatuses();
    try {
      renderSetup(await invoke("setup_status"));
    } catch {
      // Updated via push event once daemon connects.
    }
  }
}

init();
