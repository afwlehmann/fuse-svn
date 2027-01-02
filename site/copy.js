// Adds a copy button to every code block marked with data-copy. The page is complete without it.
if (navigator.clipboard) {
  const status = document.createElement("p");
  status.className = "visually-hidden";
  status.setAttribute("role", "status");
  document.body.append(status);

  for (const block of document.querySelectorAll("[data-copy]")) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "copy";
    button.textContent = "Copy";
    button.setAttribute("aria-label", `Copy: ${block.dataset.copy}`);

    const show = (text) => {
      button.textContent = text;
      status.textContent = text;
      setTimeout(() => {
        button.textContent = "Copy";
        status.textContent = "";
      }, 2000);
    };

    button.addEventListener("click", () => {
      navigator.clipboard
        .writeText(block.querySelector("code").textContent.trim())
        .then(() => show("Copied"), () => show("Failed"));
    });
    block.append(button);
  }
}
