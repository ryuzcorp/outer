# Drive Studio from code

Run JavaScript against Outer Studio with `studio_exec` — artboards, canvas ops, files, edits and screenshots. This guide is for the `studio_exec` tool: without access the tool is absent from `tools/list`, and this topic refuses like an unknown one.

## Artboards

Everything on the canvas is an artboard: one file default-exporting an Ilha component, with a size. An address like `/pricing` makes the artboard a page. A length in milliseconds makes it a video sequence. Neither makes it an image.

Read the canvas before you edit a project. Source edits apply against the current text — no base, no history to rebase over.

## The calls

All calls take positional arguments and answer JSON. Another account's or an unknown project answers `unknown project <id>`.

- `projects()` answers `[{id, name, updatedAt}]`. Start here, then pass the id as `project` to the rest.
- `createProject(name)` answers `{id, name}`. The project starts with one empty page: artboard `page` at `/`, file `pages/page.tsx`.
- `canvas(project)` answers `{artboards: [{id, name, file, x, y, width, height, path, duration}], connections, open}`. `open` is the live editor tabs: who has what selected right now.
- `files(project)` answers `string[]`: the project's file paths, including `media/` pictures and sounds.
- `read(project, file)` answers the file's text. A media file answers `{file, hash, size, type, import, use}` instead of its raw line: what the bytes are and how to import them.
- `write(project, file, text)` creates a file and answers `{file}`. It refuses an existing file — use `edit` for those — and it refuses media paths: a person adds pictures and sounds in the editor.
- `edit(project, file, old, new)` replaces `old` with `new` and answers `{file}`. `old` must occur exactly once; empty `old` appends at the end. A mismatch refuses and quotes the closest current text, so retry with more context. An edit that stops parsing is refused and the project stays as it was — unless the file already fails to parse, in which case the edit goes through, so a broken file can be repaired step by step.
- `update(project, ops)` changes the canvas layout without touching source and answers `{artboards: number}`. Ops apply atomically: the first bad op refuses the whole batch. Shapes: `{op: "add", id, file, width, height, x?, y?, name?, path?, duration?}` (create the file first with `write`; it must default-export an Ilha component), `{op: "move", id, x, y}`, `{op: "resize", id, width, height}`, `{op: "rename", id, name}`, `{op: "set", id, path?, duration?}` (change the page address or the video length; `null` clears it, and a page has no length, so setting one clears the other), `{op: "remove", id}` (removing an artboard loses its layout and connections; its file stays).
- `screenshot(project)` answers `{missing: string[]}` and attaches the PNGs to the tool result as image blocks. Screenshots are for checking your work after edits, not for reading source: `read` is exact, pixels are not. Needs an editor tab open on the project; when none is open the call says so instead of failing.

## Styling rules

Artboard files are Ilha components. Build every surface on ilha components and state, `@ilha/ui-sdk` widgets for interactive parts, and coatx recipes for surfaces and controls, with StyleX for layout — never another UI kit. Component APIs: `docs {topic: "coatx"}` and `docs {topic: "ui-sdk"}`.

## Example

```js
const ps = await studio.projects();
const c = await studio.canvas(ps[0].id);
return c.artboards.length;
```

Pictures and sounds arrive through the editor, never through code: the person uploads the bytes, the document keeps one line naming them by hash under a name carrying the hash's first 8 hex digits, and you import that file (`import photo from "./media/photo-3f2a9c1b.png"`, then `<img src={photo} />`; sounds ride the areia `Audio` component).

Bigger: create a project, write a second page, add its artboard, then screenshot to check it.

```js
const p = await studio.createProject("landing");
await studio.write(p.id, "hero.tsx", "export default function Hero() { return <h1>Hello</h1>; }\n");
await studio.update(p.id, [{op: "add", id: "hero", file: "hero.tsx", width: 1280, height: 800, path: "/hero"}]);
const shot = await studio.screenshot(p.id);
return shot.missing;
```

## Errors

A refused call throws inside the program: catch it and act on it. Unknown projects name the id. A wrong arity tells you the shape. Screenshots past 4 per run, or Studio calls past 50, refuse with their caps — restructure the program instead of retrying.

The run itself fails when the program parses neither as an expression nor as statements (the refusal quotes the real parser error with its line), when the result plus logs pass 256 KiB, or when the runner or Studio goes away mid-run (the refusal names the calls already carried out; keyed writes land once, so retrying is safe). Programs run 30 s wall clock with 200 ms CPU. Plain JavaScript only: no imports, no fetch.
