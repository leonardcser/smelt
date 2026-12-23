/** Copies `text` and reports whether it worked. */
export async function copy(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Over plain HTTP there is no clipboard API.
    const hold = (e: ClipboardEvent) => {
      e.clipboardData?.setData("text/plain", text);
      e.preventDefault();
    };
    document.addEventListener("copy", hold, { once: true });
    const copied = document.execCommand("copy");
    document.removeEventListener("copy", hold);
    return copied;
  }
}
