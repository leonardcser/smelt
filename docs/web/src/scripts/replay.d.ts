declare global {
  interface Window {
    /** Plays the recording in a `figure.term` once the player has loaded. */
    smeltReplay: { mount(figure: HTMLElement): void; unmount(figure: HTMLElement): void };
  }
}
export {};
