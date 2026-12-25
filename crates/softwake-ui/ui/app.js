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
const btnReloadSoul = document.getElementById("btn-reload-soul");

const btnHudMini = document.getElementById("btn-hud-mini");
const btnHudFull = document.getElementById("btn-hud-full");
const btnHudHide = document.getElementById("btn-hud-hide");

const backendSelect = document.getElementById("backend-select");
const xaiVoiceSelect = document.getElementById("xai-voice-select");
const btnApplyBackend = document.getElementById("btn-apply-backend");

const xaiAuthBadge = document.getElementById("xai-auth-badge");
const xaiAuthDetail = document.getElementById("xai-auth-detail");
const xaiOauthBox = document.getElementById("xai-oauth-box");
const xaiUserCode = document.getElementById("xai-user-code");
const btnOpenXaiUrl = document.getElementById("btn-open-xai-url");
const xaiOauthStatus = document.getElementById("xai-oauth-status");
const btnXaiSignin = document.getElementById("btn-xai-signin");
const btnXaiSignout = document.getElementById("btn-xai-signout");

let lastStatus = null;
let backendDirty = false;
let currentVerificationUrl = null;
let oauthPollTimer = null;

function setError(message) {
  if (!message) {
    errorBanner.hidden = true;
    errorBanner.textContent = "";
    return;
  }
  errorBanner.hidden = false;
  errorBanner.textContent = String(message);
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
}

function renderSetup(setup) {
  if (!setup) return;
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
btnReloadSoul.addEventListener("click", () => runCommand("reload_soul"));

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
      } else if (ev.event === "error") {
        setError(ev.message);
      }
    });
  }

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
