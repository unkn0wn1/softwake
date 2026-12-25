const invoke = window.__TAURI__?.core?.invoke;

const hudDot = document.getElementById("hud-dot");
const hudState = document.getElementById("hud-state");
const hudDetail = document.getElementById("hud-detail");
const hudToggleWake = document.getElementById("hud-toggle-wake");
const hudToggleMute = document.getElementById("hud-toggle-mute");
const hudControls = document.getElementById("hud-controls");

let lastStatus = null;

function render(status) {
  lastStatus = status;
  hudDot.className = `dot dot-${status.state}`;
  hudState.textContent = status.state;
  hudDetail.textContent = status.detail || (status.capture_running ? "Listening locally" : "Capture off");

  if (status.state === "awake") {
    hudToggleWake.textContent = "Sleep";
  } else if (status.state === "hibernate") {
    hudToggleWake.textContent = "Resume";
  } else {
    hudToggleWake.textContent = "Wake";
  }
  hudToggleMute.textContent = status.mic_muted ? "Unmute" : "Mute";
}

async function poll() {
  if (!invoke) return;
  try {
    const status = await invoke("status");
    render(status);
  } catch {
    hudState.textContent = "offline";
    hudDetail.textContent = "Daemon unreachable";
  }
}

hudToggleWake.addEventListener("click", async () => {
  if (!invoke || !lastStatus) return;
  const cmd =
    lastStatus.state === "awake"
      ? "sleep"
      : lastStatus.state === "hibernate"
        ? "resume"
        : "wake";
  try {
    render(await invoke(cmd));
  } catch (err) {
    hudDetail.textContent = String(err);
  }
});

hudToggleMute.addEventListener("click", async () => {
  if (!invoke || !lastStatus) return;
  try {
    render(await invoke("set_mic_mute", { muted: !lastStatus.mic_muted }));
  } catch (err) {
    hudDetail.textContent = String(err);
  }
});

hudControls.addEventListener("click", () => {
  if (invoke) invoke("show_settings").catch(() => {});
});

if (invoke) {
  poll();
  setInterval(poll, 1500);
}
