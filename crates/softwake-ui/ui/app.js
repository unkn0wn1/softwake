const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

const statePill = document.getElementById("state-pill");
const phasePill = document.getElementById("phase-pill");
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

let lastStatus = null;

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

function renderStatus(status) {
  if (!status) return;
  lastStatus = status;
  statePill.textContent = status.state;
  statePill.className = `pill pill-${status.state}`;
  renderPhase(status.turn_phase);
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

async function init() {
  if (listen) {
    await listen("softwake://status", (e) => {
      setError(null);
      renderStatus(e.payload);
    });
    await listen("softwake://setup", (e) => renderSetup(e.payload));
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
    try {
      const status = await invoke("status");
      setError(null);
      renderStatus(status);
    } catch (err) {
      setError(`Daemon unreachable: ${err}`);
    }
    try {
      renderSetup(await invoke("setup_status"));
    } catch {
      // Updated via push event once daemon connects.
    }
  }
}

init();
