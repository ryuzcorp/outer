/** Names and downloads for exported files. */

/** Characters some system refuses in a file name. */
const UNSAFE = /[\p{Cc}\\/:*?"<>|]+/gu;

/** A file name from an artboard's name, safe on every desktop. */
export const fileName = (name: string, extension: string, suffix = ""): string => {
  const base = name
    .replaceAll(UNSAFE, " ")
    .replaceAll(/\s+/gu, " ")
    .slice(0, 100)
    // A leading dot hides the file, a trailing one is lost on Windows.
    .replaceAll(/^[\s.]+|[\s.]+$/gu, "");

  return `${base === "" ? "artboard" : base}${suffix}.${extension}`;
};

/** Hand `blob` to the browser as a download called `name`. */
export const download = (blob: Blob, name: string): void => {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  // The browser reads the file after the click returns.
  setTimeout(() => URL.revokeObjectURL(url), 60_000);
};
