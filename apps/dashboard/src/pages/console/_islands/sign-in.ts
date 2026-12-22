// Where a signed-out console request sends the human: the sign-in form, told
// to come back here (`next`, query included, so a shareable `?code=` or
// `?upgrade=1` survives the round trip) and handed the signup attribution the
// site put on the console link (`apps/website/public/signup-source.js`). The sign-in
// form only reads attribution from its own query and carries it to the
// account it creates, so dropping it here loses the source of every signup.
const ATTRIBUTION = ["utm_source", "utm_medium", "utm_campaign", "ref", "src_ref", "src_lang"];

export function signInHref(
  here: { pathname: string; search: string } = globalThis.location,
): string {
  const params = new URLSearchParams({ next: here.pathname + here.search });
  const current = new URLSearchParams(here.search);
  for (const key of ATTRIBUTION) {
    const value = current.get(key);
    if (value) params.set(key, value);
  }
  return `/console/sign-in?${params}`;
}
