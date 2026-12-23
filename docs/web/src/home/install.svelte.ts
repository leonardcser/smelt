import { methods } from "./copy";

/** The way to install that is showing. */
export const install = $state({ method: methods[0].id });

/** The command to copy: the one showing, or the first when that is a link. */
export const command = () => (methods.find((m) => m.id === install.method)?.command ?? methods[0].command)!;
