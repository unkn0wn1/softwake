const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

// Mini-Bar elements
const miniBar = document.getElementById("mini-bar");
const miniConfirmBar = document.getElementById("mini-confirm-bar");
const miniConfirmTool = document.getElementById("mini-confirm-tool");
const miniConfirmTitle = document.getElementById("mini-confirm-title");
const miniConfirmTaint = document.getElementById("mini-confirm-taint");
const miniConfirmSummary = document.getElementById("mini-confirm-summary");
const miniConfirmScrollHint = document.getElementById("mini-confirm-scroll-hint");
const miniConfirmCountdown = document.getElementById("mini-confirm-countdown");
const miniConfirmProgress = document.getElementById("mini-confirm-progress");
const miniConfirmAlways = document.getElementById("mini-confirm-always");
const miniConfirmApprove = document.getElementById("mini-confirm-approve");
const miniConfirmCancel = document.getElementById("mini-confirm-cancel");
const miniCaptureBadge = document.getElementById("mini-capture-badge");
const miniYoloBadge = document.getElementById("mini-yolo-badge");
const miniStateBtn = document.getElementById("mini-state-btn");
const miniStateGlyph = document.getElementById("mini-state-glyph");
const miniForm = document.getElementById("mini-form");
const miniInput = document.getElementById("mini-input");
const miniPhaseDot = document.getElementById("mini-phase-dot");
const miniMuteBtn = document.getElementById("mini-mute");
const miniMuteIcon = document.getElementById("mini-mute-icon");
const miniExpandBtn = document.getElementById("mini-expand");
const miniHideBtn = document.getElementById("mini-hide");

// Full HUD elements
const fullHud = document.getElementById("full-hud");
const hudOrb = document.getElementById("hud-orb");
const hudState = document.getElementById("hud-state");
const hudPhase = document.getElementById("hud-phase");
const hudBackend = document.getElementById("hud-backend");
const hudCaptureBadge = document.getElementById("hud-capture-badge");
const hudYoloBadge = document.getElementById("hud-yolo-badge");
const hudDetail = document.getElementById("hud-detail");
const hudLevelBar = document.getElementById("hud-level-bar");
const hudSetupBanner = document.getElementById("hud-setup-banner");
const hudSetupTitle = document.getElementById("hud-setup-title");
const hudSetupDetail = document.getElementById("hud-setup-detail");
const hudFeed = document.getElementById("hud-feed");
const hudConfirmCard = document.getElementById("hud-confirm-card");
const hudConfirmTool = document.getElementById("hud-confirm-tool");
const hudConfirmTitle = document.getElementById("hud-confirm-title");
const hudConfirmTaint = document.getElementById("hud-confirm-taint");
const hudConfirmCountdown = document.getElementById("hud-confirm-countdown");
const hudConfirmSummary = document.getElementById("hud-confirm-summary");
const hudConfirmScrollHint = document.getElementById("hud-confirm-scroll-hint");
const hudConfirmProgress = document.getElementById("hud-confirm-progress");
const hudConfirmAlways = document.getElementById("hud-confirm-always");
const hudConfirmApprove = document.getElementById("hud-confirm-approve");
const hudConfirmCancel = document.getElementById("hud-confirm-cancel");
const hudTextForm = document.getElementById("hud-text-form");
const hudTextInput = document.getElementById("hud-text-input");
const hudTextSend = document.getElementById("hud-text-send");

const btnWake = document.getElementById("hud-btn-wake");
const btnSleep = document.getElementById("hud-btn-sleep");
const btnHibernate = document.getElementById("hud-btn-hibernate");
const btnResume = document.getElementById("hud-btn-resume");
const btnMute = document.getElementById("hud-btn-mute");
const btnMinimize = document.getElementById("hud-minimize");
const btnHide = document.getElementById("hud-hide");
const btnControls = document.getElementById("hud-controls");

const MAX_FEED_ITEMS = 40;
const CONFIRM_TICK_MS = 250;
const SCREEN_CAPTURE_MIN_MS = 1400;
const SCREEN_CAPTURE_SAFETY_MS = 10000;
const SHELL_SCROLL_HINT_TEXT =
  "Command continues below — scroll to the end to review before running";
const SHELL_SCROLL_LOCK_TITLE = "Scroll to the end of the command to enable Run";

const GLYPH_SLEEP = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
    <path d="M14.5 11.8A5.8 5.8 0 0 1 8.2 5.5a5.8 5.8 0 1 0 6.3 6.3Z" />
  </svg>`;

const GLYPH_AWAKE = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round">
    <rect x="7" y="3" width="6" height="8.5" rx="3" />
    <path d="M4.5 9.8a5.5 5.5 0 0 0 11 0" />
    <path d="M10 15.3V17.5" />
  </svg>`;

const GLYPH_THINKING = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="currentColor">
    <circle cx="5.2" cy="10" r="1.7" />
    <circle cx="10" cy="10" r="1.7" />
    <circle cx="14.8" cy="10" r="1.7" />
  </svg>`;

const GLYPH_SPEAKING = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round">
    <path d="M4.5 8.2v3.6" />
    <path d="M8.2 5.5v9" />
    <path d="M11.8 4v12" />
    <path d="M15.5 7.5v5" />
  </svg>`;

const GLYPH_HIBERNATE = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
    <path d="M10 3v6.5" />
    <path d="M6 6.2a5.5 5.5 0 1 0 8 0" />
  </svg>`;

const GLYPH_OFFLINE = `
  <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
    <circle cx="10" cy="10" r="6.5" />
    <path d="M7.5 7.5l5 5" />
  </svg>`;

const MIC_ON_SVG = `
  <rect x="7" y="2.5" width="6" height="9" rx="3" />
  <path d="M4.5 9.5a5.5 5.5 0 0 0 11 0" />
  <path d="M10 15v2.5" />`;

const MIC_MUTED_SVG = `
  <rect x="7" y="2.5" width="6" height="9" rx="3" />
  <path d="M4.5 9.5a5.5 5.5 0 0 0 9.6 3.6" />
  <path d="M10 15v2.5" />
  <path d="M3.5 3.5l13 13" />`;

let currentMode = "mini";
let currentState = "sleep";
let currentPhase = "idle";
let currentBackend = "local";
let currentCascadedSettings = {
  stt_provider: "local-moonshine",
  llm_provider: "xai",
  tts_provider: "local-kokoro",
};
let xaiSignedIn = false;
let micMuted = false;
let connected = true;
let lastSetup = null;
let activeAssistantBubble = null;

// Live speech-to-input tracking for Mini-Bar
let userDirty = false;
let showingLiveTranscript = false;
let lastTurnCompleted = false;

// Tier 2 tool confirmation banner state
let activeConfirm = null;
let confirmTimer = null;
let confirmSubmitting = false;

// Phase 2.5 YOLO warning badge state
let currentTools = null;
let lastYoloBadgeMode = "off";

// Phase 2b on-demand screen capture flash state
let captureFlashUntil = 0;
let captureFlashTimer = null;
let captureFlashSafetyTimer = null;

function syncMiniConfirmExpansion(expanded, tall = false) {
  if (!invoke || currentMode !== "mini") return;
  invoke("set_hud_confirm_expanded", {
    expanded: Boolean(expanded),
    tall: Boolean(tall),
  }).catch(() => {});
}

function setMode(mode) {
  const normalized = mode === "full" ? "full" : "mini";
  currentMode = normalized;
  document.body.dataset.mode = normalized;
  if (normalized === "mini" && activeConfirm) {
    syncMiniConfirmExpansion(true, activeConfirm.tall);
  }
  if (activeConfirm && activeConfirm.isShell) {
    requestAnimationFrame(() => {
      evaluateShellScrollGate();
      focusSafeCancelIfShell();
    });
  }
}

function applyConfirmButtonsState() {
  const scrollLocked = Boolean(
    activeConfirm && activeConfirm.scrollGateRequired && !activeConfirm.shellReviewed,
  );
  miniConfirmAlways.disabled = confirmSubmitting;
  miniConfirmCancel.disabled = confirmSubmitting;
  miniConfirmApprove.disabled = confirmSubmitting || scrollLocked;
  miniConfirmApprove.title = scrollLocked ? SHELL_SCROLL_LOCK_TITLE : "";

  hudConfirmAlways.disabled = confirmSubmitting;
  hudConfirmCancel.disabled = confirmSubmitting;
  hudConfirmApprove.disabled = confirmSubmitting || scrollLocked;
  hudConfirmApprove.title = scrollLocked ? SHELL_SCROLL_LOCK_TITLE : "";
}

function setConfirmScrollHintsVisible(visible) {
  const text = visible ? SHELL_SCROLL_HINT_TEXT : "";
  miniConfirmScrollHint.textContent = text;
  miniConfirmScrollHint.hidden = !visible;
  hudConfirmScrollHint.textContent = text;
  hudConfirmScrollHint.hidden = !visible;
}

function evaluateShellScrollGate() {
  if (!activeConfirm || !activeConfirm.isShell) {
    if (activeConfirm) {
      activeConfirm.scrollGateRequired = false;
    }
    setConfirmScrollHintsVisible(false);
    applyConfirmButtonsState();
    return;
  }

  if (activeConfirm.shellReviewed) {
    activeConfirm.scrollGateRequired = false;
    setConfirmScrollHintsVisible(false);
    applyConfirmButtonsState();
    return;
  }

  const summaryEl =
    currentMode === "mini" ? miniConfirmSummary : hudConfirmSummary;
  const overflows = summaryEl.scrollHeight > summaryEl.clientHeight + 2;
  const atBottom =
    summaryEl.scrollTop + summaryEl.clientHeight >= summaryEl.scrollHeight - 4;

  if (overflows && !atBottom) {
    activeConfirm.scrollGateRequired = true;
    setConfirmScrollHintsVisible(true);
  } else {
    if (overflows && atBottom) {
      activeConfirm.shellReviewed = true;
    }
    activeConfirm.scrollGateRequired = false;
    setConfirmScrollHintsVisible(false);
  }
  applyConfirmButtonsState();
}

function handleConfirmSummaryScroll(summaryEl) {
  if (
    !activeConfirm ||
    !activeConfirm.isShell ||
    !activeConfirm.scrollGateRequired ||
    activeConfirm.shellReviewed
  ) {
    return;
  }
  if (summaryEl.scrollTop + summaryEl.clientHeight >= summaryEl.scrollHeight - 4) {
    activeConfirm.shellReviewed = true;
    activeConfirm.scrollGateRequired = false;
    setConfirmScrollHintsVisible(false);
    applyConfirmButtonsState();
  }
}

function updateConfirmCountdown() {
  if (!activeConfirm) return;
  const remainingMs = Math.max(0, activeConfirm.deadlineMs - Date.now());
  const remainingSecs = Math.ceil(remainingMs / 1000);
  const pct =
    activeConfirm.timeoutMs > 0
      ? Math.max(0, Math.min(100, (remainingMs / activeConfirm.timeoutMs) * 100))
      : 0;
  const label = `${remainingSecs}s`;

  miniConfirmCountdown.textContent = label;
  hudConfirmCountdown.textContent = label;
  miniConfirmProgress.style.width = `${pct.toFixed(1)}%`;
  hudConfirmProgress.style.width = `${pct.toFixed(1)}%`;
}

function stopConfirmTimer() {
  if (confirmTimer !== null) {
    clearInterval(confirmTimer);
    confirmTimer = null;
  }
}

function focusSafeCancelIfShell() {
  if (!activeConfirm || !activeConfirm.isShell) return;
  requestAnimationFrame(() => {
    const cancelBtn = currentMode === "mini" ? miniConfirmCancel : hudConfirmCancel;
    if (cancelBtn && !cancelBtn.disabled && !cancelBtn.hidden) {
      cancelBtn.focus();
    }
  });
}

function showPendingConfirm(req) {
  if (!req || !req.call_id) return;
  if (activeConfirm && activeConfirm.callId === req.call_id) {
    miniConfirmBar.hidden = false;
    hudConfirmCard.hidden = false;
    if (currentMode === "mini") {
      syncMiniConfirmExpansion(true, activeConfirm.tall);
    }
    if (activeConfirm.isShell) {
      requestAnimationFrame(evaluateShellScrollGate);
    }
    return;
  }

  stopConfirmTimer();
  const timeoutMs = Math.max(1000, Number(req.timeout_ms) || 20000);
  const toolName = String(req.tool_name || "tool");
  const isShell = toolName === "run_shell";
  const taintReason =
    typeof req.taint_reason === "string" && req.taint_reason.trim().length > 0
      ? req.taint_reason.trim()
      : null;
  const canAlwaysAllow =
    Boolean(req.allow_always_allowed) && !isShell && !Boolean(taintReason);
  const tall = isShell || Boolean(taintReason);

  activeConfirm = {
    callId: String(req.call_id),
    toolName,
    summary: String(req.summary || "Confirm tool action"),
    isShell,
    taintReason,
    canAlwaysAllow,
    tall,
    scrollGateRequired: false,
    shellReviewed: false,
    timeoutMs,
    deadlineMs: Date.now() + timeoutMs,
  };
  confirmSubmitting = false;

  miniConfirmBar.classList.toggle("is-shell-danger", isShell);
  hudConfirmCard.classList.toggle("is-shell-danger", isShell);

  miniConfirmTool.textContent = toolName;
  miniConfirmTool.title = toolName;
  miniConfirmTitle.hidden = !isShell;
  miniConfirmTaint.textContent = taintReason || "";
  miniConfirmTaint.title = taintReason || "";
  miniConfirmTaint.hidden = !taintReason;
  miniConfirmSummary.textContent = activeConfirm.summary;
  miniConfirmSummary.title = activeConfirm.summary;
  miniConfirmSummary.classList.toggle("is-shell-command", isShell);
  miniConfirmSummary.scrollTop = 0;

  hudConfirmTool.textContent = toolName;
  hudConfirmTool.title = toolName;
  hudConfirmTitle.hidden = !isShell;
  hudConfirmTaint.textContent = taintReason || "";
  hudConfirmTaint.title = taintReason || "";
  hudConfirmTaint.hidden = !taintReason;
  hudConfirmSummary.textContent = activeConfirm.summary;
  hudConfirmSummary.classList.toggle("is-shell-command", isShell);
  hudConfirmSummary.scrollTop = 0;

  setConfirmScrollHintsVisible(false);

  const alwaysTooltip = `Don't ask again for ${toolName}. Change this in Controls.`;
  miniConfirmAlways.hidden = !canAlwaysAllow;
  miniConfirmAlways.title = alwaysTooltip;
  hudConfirmAlways.hidden = !canAlwaysAllow;
  hudConfirmAlways.title = alwaysTooltip;

  const approveLabel = isShell ? "Run" : "Confirm";
  miniConfirmApprove.textContent = approveLabel;
  miniConfirmApprove.classList.toggle("is-shell-run", isShell);
  hudConfirmApprove.textContent = approveLabel;
  hudConfirmApprove.classList.toggle("is-shell-run", isShell);

  applyConfirmButtonsState();
  updateConfirmCountdown();

  miniConfirmBar.hidden = false;
  hudConfirmCard.hidden = false;
  syncMiniConfirmExpansion(true, tall);
  if (isShell) {
    requestAnimationFrame(() => {
      evaluateShellScrollGate();
      focusSafeCancelIfShell();
    });
  }

  confirmTimer = setInterval(updateConfirmCountdown, CONFIRM_TICK_MS);
}

function clearPendingConfirm(expectedCallId = null) {
  if (expectedCallId && activeConfirm && activeConfirm.callId !== expectedCallId) {
    return;
  }
  const hadConfirm = activeConfirm !== null || !miniConfirmBar.hidden || !hudConfirmCard.hidden;
  stopConfirmTimer();
  activeConfirm = null;
  confirmSubmitting = false;
  setConfirmScrollHintsVisible(false);
  applyConfirmButtonsState();

  miniConfirmBar.hidden = true;
  miniConfirmBar.classList.remove("is-shell-danger");
  miniConfirmTitle.hidden = true;
  miniConfirmTaint.hidden = true;
  miniConfirmTaint.textContent = "";
  miniConfirmSummary.classList.remove("is-shell-command");
  miniConfirmSummary.scrollTop = 0;
  miniConfirmAlways.hidden = true;
  miniConfirmApprove.textContent = "Confirm";
  miniConfirmApprove.classList.remove("is-shell-run");

  hudConfirmCard.hidden = true;
  hudConfirmCard.classList.remove("is-shell-danger");
  hudConfirmTitle.hidden = true;
  hudConfirmTaint.hidden = true;
  hudConfirmTaint.textContent = "";
  hudConfirmSummary.classList.remove("is-shell-command");
  hudConfirmSummary.scrollTop = 0;
  hudConfirmAlways.hidden = true;
  hudConfirmApprove.textContent = "Confirm";
  hudConfirmApprove.classList.remove("is-shell-run");

  miniConfirmProgress.style.width = "100%";
  hudConfirmProgress.style.width = "100%";
  if (hadConfirm) {
    syncMiniConfirmExpansion(false, false);
  }
}

async function respondToConfirm(approved, alwaysAllow = false) {
  if (!activeConfirm || confirmSubmitting || !invoke) return;
  if (approved && activeConfirm.scrollGateRequired && !activeConfirm.shellReviewed) {
    return;
  }
  const callId = activeConfirm.callId;
  const allowPersist = Boolean(approved && alwaysAllow && activeConfirm.canAlwaysAllow);
  confirmSubmitting = true;
  applyConfirmButtonsState();
  try {
    const status = await invoke("respond_tool_confirm", {
      callId,
      approved,
      alwaysAllow: allowPersist,
    });
    applyStatus(status);
  } catch (err) {
    const message = String(err);
    hudDetail.textContent = message;
    appendBubble("error", message);
    if (activeConfirm && activeConfirm.callId === callId) {
      confirmSubmitting = false;
      applyConfirmButtonsState();
    }
  }
}

function triggerYoloBadgeFlashOnce(el) {
  el.classList.remove("yolo-flash-once");
  void el.offsetWidth;
  el.classList.add("yolo-flash-once");
}

function resolveYoloBadgeMode() {
  if (!connected || !currentTools || !currentTools.enabled || !currentTools.shell_enabled) {
    return "off";
  }
  if (currentTools.shell_mode === "full_yolo") {
    return "full_yolo";
  }
  if (currentTools.shell_mode === "taint_aware_yolo") {
    return "taint_aware_yolo";
  }
  return "off";
}

function updateYoloBadges() {
  const mode = resolveYoloBadgeMode();
  const badges = [miniYoloBadge, hudYoloBadge];

  if (mode === "off") {
    for (const badge of badges) {
      badge.hidden = true;
      badge.classList.remove("yolo-full", "yolo-taint", "yolo-flash-once");
    }
    lastYoloBadgeMode = "off";
    return;
  }

  const isFull = mode === "full_yolo";
  const label = isFull ? "YOLO" : "TAINT-YOLO";
  const tooltip = isFull
    ? "Shell commands run without asking. Click to change."
    : "Shell commands run on clean sessions; tainted sessions ask first. Click to change.";
  const justArmed = mode !== lastYoloBadgeMode;

  for (const badge of badges) {
    badge.textContent = label;
    badge.title = tooltip;
    badge.setAttribute("aria-label", `${label}: ${tooltip}`);
    badge.classList.toggle("yolo-full", isFull);
    badge.classList.toggle("yolo-taint", !isFull);
    badge.hidden = false;
    if (justArmed) {
      triggerYoloBadgeFlashOnce(badge);
    }
  }
  lastYoloBadgeMode = mode;
}

function clearScreenCaptureFlashNow() {
  if (captureFlashTimer !== null) {
    clearTimeout(captureFlashTimer);
    captureFlashTimer = null;
  }
  if (captureFlashSafetyTimer !== null) {
    clearTimeout(captureFlashSafetyTimer);
    captureFlashSafetyTimer = null;
  }
  captureFlashUntil = 0;
  miniBar.classList.remove("capture-flash");
  fullHud.classList.remove("capture-flash");
  miniCaptureBadge.hidden = true;
  hudCaptureBadge.hidden = true;
}

function triggerScreenCaptureFlash() {
  if (captureFlashTimer !== null) {
    clearTimeout(captureFlashTimer);
    captureFlashTimer = null;
  }
  if (captureFlashSafetyTimer !== null) {
    clearTimeout(captureFlashSafetyTimer);
    captureFlashSafetyTimer = null;
  }
  captureFlashUntil = Date.now() + SCREEN_CAPTURE_MIN_MS;

  miniBar.classList.remove("capture-flash");
  fullHud.classList.remove("capture-flash");
  void miniBar.offsetWidth;
  miniBar.classList.add("capture-flash");
  fullHud.classList.add("capture-flash");
  miniCaptureBadge.hidden = false;
  hudCaptureBadge.hidden = false;

  captureFlashSafetyTimer = setTimeout(() => {
    captureFlashSafetyTimer = null;
    clearScreenCaptureFlashNow();
  }, SCREEN_CAPTURE_SAFETY_MS);
}

function endScreenCaptureFlash() {
  if (captureFlashTimer !== null) {
    clearTimeout(captureFlashTimer);
    captureFlashTimer = null;
  }
  const remaining = captureFlashUntil - Date.now();
  if (remaining > 0) {
    captureFlashTimer = setTimeout(() => {
      captureFlashTimer = null;
      clearScreenCaptureFlashNow();
    }, remaining);
  } else {
    clearScreenCaptureFlashNow();
  }
}

function clearLiveTranscriptIfUnedited() {
  if (showingLiveTranscript && !userDirty) {
    miniInput.value = "";
    miniInput.classList.remove("live-transcript");
    showingLiveTranscript = false;
  }
}

function computeCascadedMissingSetup(setup, cascadedSettings) {
  if (!setup) {
    return { issues: [], missingLocalLlm: false };
  }
  const cfg = cascadedSettings || {};
  const sttProvider = String(cfg.stt_provider || "local-moonshine")
    .trim()
    .toLowerCase();
  const llmProvider = String(cfg.llm_provider || "xai")
    .trim()
    .toLowerCase();
  const ttsProvider = String(cfg.tts_provider || "local-kokoro")
    .trim()
    .toLowerCase();

  const needsLocalStt = sttProvider === "local-moonshine";
  const needsLocalTts = ttsProvider === "local-kokoro";
  const needsLocalLlm = llmProvider === "local-llama";

  const requiredStages = new Set(["vad", "kws"]);
  if (needsLocalStt) requiredStages.add("stt");
  if (needsLocalTts) requiredStages.add("tts");
  if (needsLocalLlm) requiredStages.add("llm");

  const issues = [];
  let missingLocalLlm = false;

  if (!setup.soul_ready) {
    issues.push("soul pack");
  }

  if (Array.isArray(setup.models) && setup.models.length > 0) {
    for (const m of setup.models) {
      if (m && requiredStages.has(m.stage) && !m.installed) {
        issues.push(m.name || m.id || m.stage);
        if (m.stage === "llm") {
          missingLocalLlm = true;
        }
      }
    }
  } else if (Array.isArray(setup.missing_models) && setup.missing_models.length > 0) {
    for (const rawName of setup.missing_models) {
      const name = String(rawName || "");
      const lower = name.toLowerCase();
      const isSleepGate =
        lower.includes("vad") || lower.includes("kws") || lower.includes("zipformer");
      const isStt =
        lower.includes("moonshine") || lower.includes("parakeet") || lower.includes("stt");
      const isTts = lower.includes("kokoro") || lower.includes("tts");
      const isLlm =
        lower.includes("qwen") ||
        lower.includes("llama") ||
        lower.includes("gguf") ||
        lower.includes("llm");

      if (
        isSleepGate ||
        (needsLocalStt && isStt) ||
        (needsLocalTts && isTts) ||
        (needsLocalLlm && isLlm)
      ) {
        issues.push(name);
        if (isLlm) {
          missingLocalLlm = true;
        }
      }
    }
  }

  return { issues, missingLocalLlm };
}

function renderSetupBanner() {
  if (!lastSetup) {
    hudSetupBanner.hidden = true;
    return;
  }

  if (currentBackend === "xai-s2s") {
    const issues = [];
    if (!lastSetup.soul_ready) {
      issues.push("soul pack");
    }
    if (Array.isArray(lastSetup.models)) {
      for (const m of lastSetup.models) {
        if ((m.stage === "vad" || m.stage === "kws") && !m.installed) {
          issues.push(m.name || m.id);
        }
      }
    }
    if (!xaiSignedIn) {
      issues.push("xAI sign-in");
    }

    if (issues.length === 0) {
      hudSetupBanner.hidden = true;
      return;
    }

    hudSetupBanner.hidden = false;
    hudSetupTitle.textContent = "xAI S2S setup needed";
    const parts = [];
    if (!xaiSignedIn) {
      parts.push("Sign in to xAI in Controls or run `softwaked login xai`.");
    }
    const localMissing = issues.filter((item) => item !== "xAI sign-in");
    if (localMissing.length > 0) {
      parts.push(`Missing local Sleep Gate: ${localMissing.join(", ")} (run \`softwaked setup\`).`);
    }
    hudSetupDetail.textContent = parts.join(" ");
    return;
  }

  if (currentBackend === "cascaded") {
    const { issues, missingLocalLlm } = computeCascadedMissingSetup(
      lastSetup,
      currentCascadedSettings,
    );
    if (issues.length === 0) {
      hudSetupBanner.hidden = true;
      return;
    }
    hudSetupBanner.hidden = false;
    hudSetupTitle.textContent = "Cascaded setup needed";
    const setupCmd = missingLocalLlm ? "softwaked setup --with-llm" : "softwaked setup";
    hudSetupDetail.textContent = `Missing: ${issues.join(", ")} (run \`${setupCmd}\`).`;
    return;
  }

  if (lastSetup.ready) {
    hudSetupBanner.hidden = true;
    return;
  }

  hudSetupBanner.hidden = false;
  hudSetupTitle.textContent = "Setup incomplete";
  const missing = [];
  if (!lastSetup.soul_ready) missing.push("soul pack");
  if (Array.isArray(lastSetup.missing_models) && lastSetup.missing_models.length > 0) {
    missing.push(...lastSetup.missing_models);
  }
  hudSetupDetail.textContent =
    missing.length > 0
      ? `Missing: ${missing.join(", ")}. Run \`softwaked setup\` / \`softwaked doctor\`.`
      : "Run `softwaked setup` and `softwaked doctor`.";
}

function updateMiniBarVisuals() {
  const phase = currentPhase || "idle";
  let visualState = currentState;
  let glyph = GLYPH_SLEEP;
  let actionHint = "Click to Wake";

  if (!connected) {
    visualState = "disconnected";
    glyph = GLYPH_OFFLINE;
    actionHint = "Daemon unreachable";
  } else if (currentState === "hibernate") {
    visualState = "hibernate";
    glyph = GLYPH_HIBERNATE;
    actionHint = "Click to Resume";
  } else if (currentState === "awake") {
    actionHint = "Click to Sleep";
    if (phase === "thinking") {
      visualState = "thinking";
      glyph = GLYPH_THINKING;
    } else if (phase === "speaking") {
      visualState = "speaking";
      glyph = GLYPH_SPEAKING;
    } else {
      visualState = "listening";
      glyph = GLYPH_AWAKE;
    }
  }

  miniStateBtn.className = `mini-state-btn state-${visualState}`;
  miniStateGlyph.innerHTML = glyph;
  const phaseLabel = currentState === "awake" ? ` (${phase})` : "";
  miniStateBtn.title = `${connected ? currentState : "offline"}${phaseLabel} · ${currentBackend} — ${actionHint}`;

  miniPhaseDot.className = `mini-phase-dot phase-${connected && currentState === "awake" ? phase : "idle"}`;
  miniPhaseDot.title = connected
    ? currentState === "awake"
      ? `${phase} · ${currentBackend}`
      : `${currentState} · ${currentBackend}`
    : "disconnected";

  miniMuteBtn.classList.toggle("is-muted", micMuted);
  miniMuteBtn.title = micMuted ? "Unmute microphone" : "Mute microphone";
  miniMuteIcon.innerHTML = micMuted ? MIC_MUTED_SVG : MIC_ON_SVG;

  if (!connected) {
    miniInput.placeholder = "Daemon unreachable…";
  } else if (currentState === "hibernate") {
    miniInput.placeholder = "Hibernated — click icon to resume";
  } else if (currentState === "awake") {
    if (phase === "thinking") {
      miniInput.placeholder = "Thinking…";
    } else if (phase === "speaking") {
      miniInput.placeholder = "Speaking… type to interrupt";
    } else {
      miniInput.placeholder = "Listening… speak or type + Enter";
    }
  } else {
    miniInput.placeholder = 'Say "Hey Softwake" or type + Enter…';
  }
}

function updateControls() {
  hudOrb.className = `orb orb-${connected ? currentState : "disconnected"}`;
  hudState.textContent = connected ? currentState : "offline";

  const phase = connected ? currentPhase || "idle" : "idle";
  hudPhase.textContent = phase;
  hudPhase.className = `phase-pill phase-${phase}`;

  hudBackend.textContent = currentBackend;
  const backendClass =
    currentBackend === "xai-s2s"
      ? "xai-s2s"
      : currentBackend === "cascaded"
        ? "cascaded"
        : "local";
  hudBackend.className = `backend-pill backend-${backendClass}`;

  const isSleep = connected && currentState === "sleep";
  const isAwake = connected && currentState === "awake";
  const isHibernate = connected && currentState === "hibernate";

  btnWake.disabled = !isSleep;
  btnWake.hidden = isHibernate;
  btnSleep.disabled = !isAwake;
  btnSleep.hidden = !isAwake;
  btnHibernate.disabled = !connected || isHibernate;
  btnHibernate.hidden = isHibernate;
  btnResume.hidden = !isHibernate;
  btnResume.disabled = !isHibernate;
  btnMute.textContent = micMuted ? "Unmute Mic" : "Mute Mic";

  hudTextInput.disabled = !isAwake;
  hudTextSend.disabled = !isAwake;
  hudTextInput.placeholder = isAwake
    ? "Speak or type a message…"
    : "Wake Softwake to type a turn…";

  updateMiniBarVisuals();
  updateYoloBadges();
  renderSetupBanner();
}

function applyStatus(status) {
  if (!status) return;
  connected = true;
  currentState = status.state || "sleep";
  currentPhase = status.turn_phase || "idle";
  currentBackend = status.backend || currentBackend;
  if (typeof status.xai_signed_in === "boolean") {
    xaiSignedIn = status.xai_signed_in;
  }
  if (status.tools) {
    currentTools = status.tools;
  }
  if (status.cascaded_settings) {
    currentCascadedSettings = status.cascaded_settings;
  }
  micMuted = Boolean(status.mic_muted);
  hudDetail.textContent =
    status.detail ||
    (status.capture_running ? "Listening locally" : "Capture off");
  if (typeof status.capture_level === "number") {
    applyAudioLevel(status.capture_level, false);
  } else if (!status.capture_running) {
    applyAudioLevel(0, false);
  }
  if (status.pending_confirm && currentState === "awake") {
    showPendingConfirm(status.pending_confirm);
  } else if (!status.pending_confirm || currentState !== "awake") {
    clearPendingConfirm();
  }
  updateControls();
}

function applySetup(setup) {
  lastSetup = setup || null;
  renderSetupBanner();
}

function applyAudioLevel(rms, speechActive) {
  const clamped = Math.max(0, Math.min(1, Number(rms) || 0));
  const pct = Math.min(100, Math.round(Math.sqrt(clamped) * 140));
  hudLevelBar.style.width = `${pct}%`;
  hudLevelBar.classList.toggle("speech-active", Boolean(speechActive));

  const scale = 1 + Math.min(0.28, clamped * 0.65);
  hudOrb.style.transform = `scale(${scale.toFixed(3)})`;
}

function appendBubble(role, text) {
  const el = document.createElement("div");
  el.className = `bubble bubble-${role}`;
  el.textContent = text;
  hudFeed.appendChild(el);
  while (hudFeed.children.length > MAX_FEED_ITEMS) {
    hudFeed.removeChild(hudFeed.firstChild);
  }
  hudFeed.scrollTop = hudFeed.scrollHeight;
  return el;
}

function handleDaemonEvent(ev) {
  if (!ev || !ev.event) return;
  connected = true;
  switch (ev.event) {
    case "state_changed":
      currentState = ev.state || currentState;
      currentPhase = ev.turn_phase || "idle";
      if (ev.backend) currentBackend = ev.backend;
      if (typeof ev.xai_signed_in === "boolean") {
        xaiSignedIn = ev.xai_signed_in;
      }
      micMuted = Boolean(ev.mic_muted);
      if (ev.detail) hudDetail.textContent = ev.detail;
      if (currentState !== "awake") {
        activeAssistantBubble = null;
        clearLiveTranscriptIfUnedited();
        clearPendingConfirm();
      }
      if (!ev.capture_running) {
        applyAudioLevel(0, false);
      }
      updateControls();
      break;

    case "audio_level":
      applyAudioLevel(ev.rms, ev.speech_active);
      break;

    case "wake_detected":
      hudDetail.textContent = `Wake: "${ev.phrase}"`;
      clearLiveTranscriptIfUnedited();
      break;

    case "sleep_detected":
      hudDetail.textContent = `Sleep: "${ev.phrase}"`;
      activeAssistantBubble = null;
      clearLiveTranscriptIfUnedited();
      break;

    case "turn_phase_changed":
      currentPhase = ev.phase || "idle";
      if (currentPhase === "listening" && lastTurnCompleted) {
        clearLiveTranscriptIfUnedited();
        lastTurnCompleted = false;
      }
      updateControls();
      break;

    case "transcript": {
      const text = ev.text || "";
      activeAssistantBubble = null;
      lastTurnCompleted = false;
      appendBubble("user", text);
      if (!userDirty) {
        miniInput.value = text;
        miniInput.classList.add("live-transcript");
        showingLiveTranscript = true;
      }
      break;
    }

    case "assistant_delta":
      if (!activeAssistantBubble) {
        activeAssistantBubble = appendBubble("assistant", "");
      }
      activeAssistantBubble.textContent += ev.text || "";
      hudFeed.scrollTop = hudFeed.scrollHeight;
      if (currentPhase !== "speaking") {
        miniPhaseDot.title = "Receiving reply…";
      }
      break;

    case "turn_completed":
      lastTurnCompleted = true;
      if (activeAssistantBubble) {
        if (ev.reply) activeAssistantBubble.textContent = ev.reply;
        activeAssistantBubble = null;
      } else if (ev.reply) {
        appendBubble("assistant", ev.reply);
      }
      break;

    case "barge_in":
      activeAssistantBubble = null;
      clearLiveTranscriptIfUnedited();
      hudDetail.textContent = "Barge-in interrupted speech";
      appendBubble("system", "Interrupted (barge-in)");
      break;

    case "tool_confirm_requested":
      showPendingConfirm(ev);
      hudDetail.textContent = `Confirm ${ev.tool_name || "tool"}?`;
      break;

    case "tool_confirm_resolved": {
      clearPendingConfirm(ev.call_id);
      const outcome = ev.approved ? "approved" : "cancelled";
      const reason = ev.reason ? ` (${ev.reason})` : "";
      appendBubble("system", `Tool confirmation ${outcome}${reason}`);
      break;
    }

    case "tool_execution_started": {
      const tierLabel = ev.tier === "read_only" ? "Tier 1" : "Tier 2";
      const name = ev.tool_name || "tool";
      hudDetail.textContent = `Running ${name}…`;
      appendBubble("tool", `Running ${name} (${tierLabel})…`);
      break;
    }

    case "tool_execution_finished": {
      const name = ev.tool_name || "tool";
      const summary = ev.summary || (ev.ok ? "completed" : "failed");
      hudDetail.textContent = ev.ok ? `${name} done` : `${name} failed`;
      appendBubble(ev.ok ? "tool" : "error", `${ev.ok ? "✓" : "✕"} ${name}: ${summary}`);
      break;
    }

    case "screen_capture_indicator":
      if (ev.active) {
        triggerScreenCaptureFlash();
        hudDetail.textContent = ev.detail || "Capturing single screen frame…";
      } else {
        endScreenCaptureFlash();
      }
      break;

    case "tools_settings_changed":
      if (ev.tools) {
        currentTools = ev.tools;
        updateYoloBadges();
      }
      break;

    case "cascaded_settings_changed":
      if (ev.settings) {
        currentCascadedSettings = ev.settings;
        renderSetupBanner();
      }
      break;

    case "error":
      activeAssistantBubble = null;
      hudDetail.textContent = ev.message || "Daemon error";
      appendBubble("error", ev.message || "Daemon error");
      miniInput.placeholder = ev.message || "Daemon error";
      break;

    default:
      break;
  }
}

async function runCmd(cmd, args = {}) {
  if (!invoke) return null;
  try {
    const status = await invoke(cmd, args);
    applyStatus(status);
    return status;
  } catch (err) {
    const message = String(err);
    hudDetail.textContent = message;
    miniInput.placeholder = message;
    return null;
  }
}

// Mini-Bar interactions
miniStateBtn.addEventListener("click", () => {
  if (!connected) return;
  if (currentState === "sleep") {
    runCmd("wake");
  } else if (currentState === "awake") {
    runCmd("sleep");
  } else if (currentState === "hibernate") {
    runCmd("resume");
  }
});

miniInput.addEventListener("focus", () => {
  clearLiveTranscriptIfUnedited();
});

miniInput.addEventListener("input", () => {
  showingLiveTranscript = false;
  miniInput.classList.remove("live-transcript");
  userDirty = miniInput.value.length > 0;
});

miniInput.addEventListener("blur", () => {
  if (!miniInput.value.trim()) {
    userDirty = false;
  }
});

miniForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = miniInput.value.trim();
  if (!text || !invoke) return;

  miniInput.value = "";
  userDirty = false;
  showingLiveTranscript = false;
  miniInput.classList.remove("live-transcript");

  if (!connected) {
    miniInput.placeholder = "Daemon unreachable…";
    return;
  }
  if (currentState === "hibernate") {
    miniInput.placeholder = "Resume Softwake before sending text";
    return;
  }
  if (currentState === "sleep") {
    const woke = await runCmd("wake");
    if (!woke || woke.state !== "awake") {
      return;
    }
  }
  await runCmd("send_text_turn", { text });
});

miniMuteBtn.addEventListener("click", () =>
  runCmd("set_mic_mute", { muted: !micMuted }),
);

miniExpandBtn.addEventListener("click", () => {
  if (invoke) {
    invoke("set_hud_mode", { mode: "full" })
      .then((m) => setMode(m))
      .catch(() => {});
  }
});

miniHideBtn.addEventListener("click", () => {
  if (invoke) invoke("hide_hud").catch(() => {});
});

miniConfirmAlways.addEventListener("click", () => respondToConfirm(true, true));
miniConfirmApprove.addEventListener("click", () => respondToConfirm(true, false));
miniConfirmCancel.addEventListener("click", () => respondToConfirm(false, false));
hudConfirmAlways.addEventListener("click", () => respondToConfirm(true, true));
hudConfirmApprove.addEventListener("click", () => respondToConfirm(true, false));
hudConfirmCancel.addEventListener("click", () => respondToConfirm(false, false));

miniConfirmSummary.addEventListener("scroll", () =>
  handleConfirmSummaryScroll(miniConfirmSummary),
);
hudConfirmSummary.addEventListener("scroll", () =>
  handleConfirmSummaryScroll(hudConfirmSummary),
);
window.addEventListener("resize", () => {
  if (activeConfirm && activeConfirm.isShell) {
    requestAnimationFrame(evaluateShellScrollGate);
  }
});

function openShellControls() {
  if (invoke) {
    invoke("show_settings", { section: "shell" }).catch(() => {});
  }
}

miniYoloBadge.addEventListener("click", openShellControls);
hudYoloBadge.addEventListener("click", openShellControls);
miniYoloBadge.addEventListener("animationend", () => {
  miniYoloBadge.classList.remove("yolo-flash-once");
});
hudYoloBadge.addEventListener("animationend", () => {
  hudYoloBadge.classList.remove("yolo-flash-once");
});

window.addEventListener("beforeunload", () => {
  stopConfirmTimer();
  clearScreenCaptureFlashNow();
});

// Full HUD interactions
btnWake.addEventListener("click", () => runCmd("wake"));
btnSleep.addEventListener("click", () => runCmd("sleep"));
btnHibernate.addEventListener("click", () => runCmd("hibernate"));
btnResume.addEventListener("click", () => runCmd("resume"));
btnMute.addEventListener("click", () =>
  runCmd("set_mic_mute", { muted: !micMuted }),
);
btnMinimize.addEventListener("click", () => {
  if (invoke) {
    invoke("set_hud_mode", { mode: "mini" })
      .then((m) => setMode(m))
      .catch(() => {});
  }
});
btnHide.addEventListener("click", () => {
  if (invoke) invoke("hide_hud").catch(() => {});
});
btnControls.addEventListener("click", () => {
  if (invoke) invoke("show_settings").catch(() => {});
});

hudTextForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = hudTextInput.value.trim();
  if (!text || !invoke) return;
  hudTextInput.value = "";
  await runCmd("send_text_turn", { text });
});

async function init() {
  if (listen) {
    await listen("softwake://hud-mode", (e) => {
      if (typeof e.payload === "string") setMode(e.payload);
    });
    await listen("softwake://event", (e) => handleDaemonEvent(e.payload));
    await listen("softwake://status", (e) => applyStatus(e.payload));
    await listen("softwake://setup", (e) => applySetup(e.payload));
    await listen("softwake://xai-auth", (e) => {
      if (e.payload && typeof e.payload.signed_in === "boolean") {
        xaiSignedIn = e.payload.signed_in;
        renderSetupBanner();
      }
    });
    await listen("softwake://disconnected", () => {
      connected = false;
      hudDetail.textContent = "Daemon unreachable — waiting…";
      applyAudioLevel(0, false);
      clearPendingConfirm();
      clearScreenCaptureFlashNow();
      updateControls();
    });
  }

  if (invoke) {
    try {
      setMode(await invoke("get_hud_mode"));
    } catch {
      setMode(currentMode);
    }
    try {
      const auth = await invoke("xai_auth_status");
      if (auth && typeof auth.signed_in === "boolean") {
        xaiSignedIn = auth.signed_in;
      }
    } catch {
      // Local auth check optional during early startup.
    }
    try {
      applyStatus(await invoke("status"));
    } catch {
      connected = false;
      hudDetail.textContent = "Connecting to softwaked…";
      updateControls();
    }
    try {
      applySetup(await invoke("setup_status"));
    } catch {
      // Daemon may still be starting; bridge pushes softwake://setup on connect.
    }
  }
}

init();
