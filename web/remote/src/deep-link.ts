import {pageOrigin} from "./config.js";
import {requireThat, unb64} from "./bytes.js";
const escape = (value: string) => encodeURIComponent(value)
  .replace(/[!'()*]/g, char => "%" + char.charCodeAt(0).toString(16).toUpperCase());

export function deepLink(path: string) {
  const match = /^\/#m=([A-Za-z0-9_-]+)&s=(.+)$/.exec(path);
  requireThat(match && path.length <= 2048);
  const [, machine, encoded] = match;
  const session = decodeURIComponent(encoded);
  unb64(machine, 16);
  requireThat(session && escape(session) === encoded);
  return {machine, session, url: new URL(path, pageOrigin).href};
}
