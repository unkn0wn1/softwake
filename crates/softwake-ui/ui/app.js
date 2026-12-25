const invoke = window.__TAURI__?.core?.invoke;

const statePill = document.getElementById("state-pill");
const captureValue = document.getElementById("capture-value");
const muteValue = document.getElementById("mute-value");
const soulValue = document.getElementById("soul-value");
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

function renderStatus(status) {
  lastStatus = status;
  statePill.textContent = status.state;
  statePill.className = `pill pill-${status.state}`;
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

async function refresh() {
  if (!invoke) return;
  try {
    const status = await invoke("status");
    setError(null);
    renderStatus(status);
  } catch (err) {
    setError(`Daemon unreachable: ${err}`);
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

if (invoke) {
  invoke("app_build_info")
    .then((info) => {
      buildStamp.textContent = `UI ${info.label}`;
    })
    .catch(() => {});
  refresh();
  setInterval(refresh, 1500);
}
