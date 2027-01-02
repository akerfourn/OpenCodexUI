/** Formats readable plain text when the relay is built directly with Cargo. */
export function formatMessage(element, content) {
  element.textContent = content;
  element.classList.add("plain-message");
}
