/** ARIA states are words; a bare `true` would be written as an empty value. */
export const ariaFlag = (on: boolean): "true" | "false" => (on ? "true" : "false");
