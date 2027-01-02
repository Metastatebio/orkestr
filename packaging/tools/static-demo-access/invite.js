"use strict";

(async () => {
  const fragment = new URLSearchParams(location.hash.slice(1));
  const invite = fragment.get("i");
  if (!invite) return;

  history.replaceState(null, "", location.pathname);
  const status = document.getElementById("access-status");
  status.textContent = status.dataset.check;
  try {
    const reply = await fetch("/__demo/access/invite", {
      method: "POST",
      credentials: "same-origin",
      cache: "no-store",
      referrerPolicy: "no-referrer",
      body: new URLSearchParams({ invite }),
    });
    if (reply.status === 204) {
      location.replace("/");
      return;
    }
  } catch {
    // The password form is available if the exchange cannot complete.
  }
  status.textContent = status.dataset.fail;
})();
