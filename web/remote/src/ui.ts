export const byId = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
export function node<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const element = document.createElement(tag);
  element.textContent = text;
  return element;
}
export function button(text: string, click: () => void) {
  const element = node("button", text);
  element.type = "button";
  element.onclick = click;
  return element;
}
export const status = (message: string) => { byId("status").textContent = message; };
