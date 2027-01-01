/** Serves the readable fallback when the relay is built directly with Cargo. */
export function formatMessage(element, content) {
  element.textContent = content;
  element.classList.add("plain-message");
}
