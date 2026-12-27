(() => {
  const MAIN_SHOWN_EVENT = "main-window-shown";
  const MODES = new Set(["top_right", "follow_input"]);
  const AUTO_CLOSE_VALUES = new Set([3, 5, 10, 20]);
  const { invoke } = window.__TAURI__.core;
  const appWindow = window.__TAURI__.window.getCurrentWindow();
  const form = document.getElementById("settings-form");
  const autoCloseSelect = document.getElementById("auto-close-seconds");
  const saveButton = document.getElementById("save-button");
  const status = document.getElementById("save-status");
  let loadGeneration = 0;
  let saving = false;

  function setStatus(message, kind) {
    status.textContent = message;
    status.classList.toggle("is-success", kind === "success");
    status.classList.toggle("is-error", kind === "error");
  }

  function applySettings(settings) {
    const mode =
      settings && MODES.has(settings.bubble_position)
        ? settings.bubble_position
        : "top_right";
    const input = form.querySelector(`input[value="${mode}"]`);
    if (input) {
      input.checked = true;
    }

    const seconds =
      settings && AUTO_CLOSE_VALUES.has(settings.bubble_auto_close_seconds)
        ? settings.bubble_auto_close_seconds
        : 5;
    autoCloseSelect.value = String(seconds);
  }

  async function loadSettings() {
    const generation = ++loadGeneration;
    setStatus("", "");
    try {
      const settings = await invoke("get_settings");
      if (generation !== loadGeneration) {
        return;
      }
      applySettings(settings);
    } catch (error) {
      if (generation !== loadGeneration) {
        return;
      }
      setStatus(`读取设置失败：${String(error)}`, "error");
      console.error("failed to load settings", error);
    }
  }

  form.addEventListener("change", () => {
    if (!saving) {
      setStatus("", "");
    }
  });

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (saving) {
      return;
    }

    const data = new FormData(form);
    const mode = String(data.get("bubble-position") || "");
    const seconds = Number(data.get("auto-close-seconds"));
    if (!MODES.has(mode)) {
      setStatus("请选择有效的定位模式", "error");
      return;
    }
    if (!AUTO_CLOSE_VALUES.has(seconds)) {
      setStatus("请选择有效的自动关闭时间", "error");
      return;
    }

    saving = true;
    saveButton.disabled = true;
    setStatus("正在保存...", "");
    try {
      const settings = await invoke("update_settings", {
        settings: {
          bubble_position: mode,
          bubble_auto_close_seconds: seconds,
        },
      });
      applySettings(settings);
      setStatus("修改已生效", "success");
    } catch (error) {
      setStatus(`保存失败：${String(error)}`, "error");
      console.error("failed to save settings", error);
    } finally {
      saving = false;
      saveButton.disabled = false;
    }
  });

  void window.__TAURI__.event.listen(MAIN_SHOWN_EVENT, () => {
    void loadSettings();
  });

  // Covers a recreated window whose first MAIN_SHOWN_EVENT was emitted while
  // its page was still loading.
  void appWindow.isVisible().then((visible) => {
    if (visible) {
      void loadSettings();
    }
  });
})();
