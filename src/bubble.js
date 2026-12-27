(() => {
  const CANDIDATES_EVENT = "email-candidates";
  const CANDIDATE_SELECTED_EVENT = "candidate-selected";
  const CANDIDATE_CLICKED_EVENT = "candidate-clicked";
  const BUBBLE_NOTICE_EVENT = "bubble-notice";
  const BUBBLE_HIDDEN_EVENT = "bubble-window-hidden";
  const MAX_VISIBLE_ITEMS = 5;

  const bubble = document.getElementById("bubble");
  const candidateList = document.getElementById("candidate-list");
  const notice = document.getElementById("notice");
  const slots = Array.from(candidateList.children).slice(0, MAX_VISIBLE_ITEMS);

  let candidates = [];
  let activeIndex = 0;
  let windowStart = 0;
  let bubbleActive = false;
  let adoptionRequested = false;

  function renderSlots() {
    for (let slotIndex = 0; slotIndex < slots.length; slotIndex += 1) {
      const slot = slots[slotIndex];
      const candidateIndex = windowStart + slotIndex;
      const suffix = candidates[candidateIndex];

      if (suffix === undefined) {
        delete slot.dataset.candidateIndex;
        slot.hidden = true;
        slot.textContent = "";
        slot.classList.remove("is-active");
        slot.setAttribute("aria-selected", "false");
        continue;
      }

      slot.hidden = false;
      slot.textContent = suffix;
      slot.dataset.candidateIndex = String(candidateIndex);
      const isActive = candidateIndex === activeIndex;
      slot.classList.toggle("is-active", isActive);
      slot.setAttribute("aria-selected", String(isActive));
    }
  }

  function updateActiveIndex(nextIndex, notifyRust) {
    if (!bubbleActive || adoptionRequested || candidates.length === 0) {
      return;
    }

    activeIndex =
      ((nextIndex % candidates.length) + candidates.length) %
      candidates.length;

    if (activeIndex < windowStart) {
      windowStart = activeIndex;
    } else if (activeIndex >= windowStart + MAX_VISIBLE_ITEMS) {
      windowStart = activeIndex - MAX_VISIBLE_ITEMS + 1;
    }
    windowStart = Math.max(
      0,
      Math.min(windowStart, Math.max(0, candidates.length - MAX_VISIBLE_ITEMS)),
    );

    renderSlots();

    if (notifyRust) {
      void window.__TAURI__.event
        .emit(CANDIDATE_SELECTED_EVENT, {
          index: activeIndex,
          suffix: candidates[activeIndex],
        })
        .catch((error) => {
          console.error("failed to emit candidate-selected", error);
        });
    }
  }

  function renderCandidates(nextCandidates) {
    candidates = Array.isArray(nextCandidates)
      ? nextCandidates.filter((candidate) => typeof candidate === "string")
      : [];
    activeIndex = 0;
    windowStart = 0;
    adoptionRequested = false;
    notice.hidden = true;
    notice.textContent = "";

    if (candidates.length === 0) {
      bubbleActive = false;
      bubble.hidden = true;
      return;
    }

    bubbleActive = true;
    candidateList.hidden = false;
    bubble.hidden = false;
    renderSlots();
  }

  function showNotice(message) {
    candidates = [];
    activeIndex = 0;
    windowStart = 0;
    adoptionRequested = false;
    candidateList.hidden = true;
    notice.textContent =
      typeof message === "string" && message.length > 0
        ? message
        : "已复制，按 Ctrl+V 粘贴";
    notice.hidden = false;
    bubble.hidden = false;
  }

  function hideBubbleUi() {
    bubbleActive = false;
    candidates = [];
    windowStart = 0;
    activeIndex = 0;
    adoptionRequested = false;
    bubble.hidden = true;
  }

  function clickCandidate(slot, event) {
    if (
      !bubbleActive ||
      adoptionRequested ||
      event.button !== 0 ||
      candidates.length === 0
    ) {
      return;
    }

    event.preventDefault();
    event.stopPropagation();

    const candidateIndex = Number(slot.dataset.candidateIndex);
    if (!Number.isInteger(candidateIndex) || candidates[candidateIndex] === undefined) {
      return;
    }

    updateActiveIndex(candidateIndex, false);
    adoptionRequested = true;
    void window.__TAURI__.event
      .emit(CANDIDATE_CLICKED_EVENT, {
        index: candidateIndex,
        suffix: candidates[candidateIndex],
      })
      .catch((error) => {
        adoptionRequested = false;
        console.error("failed to emit candidate-clicked", error);
      });
  }

  for (const slot of slots) {
    slot.addEventListener("mousedown", (event) => clickCandidate(slot, event));
    slot.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
    });
    slot.addEventListener("selectstart", (event) => event.preventDefault());
  }

  window.addEventListener(
    "wheel",
    (event) => {
      if (
        !bubbleActive ||
        adoptionRequested ||
        candidates.length === 0 ||
        event.deltaY === 0
      ) {
        return;
      }

      event.preventDefault();
      const direction = event.deltaY > 0 ? 1 : -1;
      updateActiveIndex(activeIndex + direction, true);
    },
    { passive: false },
  );

  void window.__TAURI__.event.listen(CANDIDATES_EVENT, (event) => {
    renderCandidates(event.payload);
  });

  void window.__TAURI__.event.listen(BUBBLE_NOTICE_EVENT, (event) => {
    showNotice(event.payload);
  });

  void window.__TAURI__.event.listen(BUBBLE_HIDDEN_EVENT, () => {
    hideBubbleUi();
  });
})();
