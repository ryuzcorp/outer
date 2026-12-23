// The destructive confirm dialog: it must render both buttons and the
// consequence without throwing. (The `coatx/button` import it styles them
// with was missing once, so every R2/D1 delete crashed with a
// ReferenceError the moment the dialog opened.)
import { expect, test } from "vite-plus/test";

import { renderHtml } from "ilha/test";

import { ConfirmModal } from "./shared.tsx";

const props = {
  busy: false,
  consequence: "This deletes logo.png forever.",
  onCancel: () => {},
  onConfirm: () => {},
  title: "Delete logo.png?",
};

test("confirm modal renders the consequence with Cancel and Delete", async () => {
  const html = await renderHtml(() => <ConfirmModal {...props} />, {
    markers: false,
    snapshot: false,
  });
  expect(html).toContain("Delete logo.png?");
  expect(html).toContain("This deletes logo.png forever.");
  expect(html).toContain("Cancel");
  expect(html).toContain("Delete");
});

test("confirm modal shows busy text and the failure", async () => {
  const html = await renderHtml(
    () => (
      <ConfirmModal {...props} busy={true} busyLabel="Deleting…" error="cello refused the delete" />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Deleting…");
  expect(html).toContain("cello refused the delete");
});
