/** Thrown by the browser preview for what only the desktop app can do, so that a view can say so in its own language. */
export class DesktopRequiredError extends Error {
  override name = "DesktopRequiredError";
}
