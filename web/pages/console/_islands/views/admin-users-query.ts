// Pure query builder for the admin Users directory (no JSX, no ilha,
// so bun can unit-test it like the All Apps rules).
export interface AdminUsersParams {
  q?: string;
  plan?: string;
  status?: string;
  created?: string;
  sort?: string;
  order?: string;
  limit?: number;
  before?: string | null;
}

/** Query builder: skips empty filters. */
export function adminUsersQuery(params: AdminUsersParams): string {
  const qs = new URLSearchParams();
  if (params.q !== undefined && params.q !== "") qs.set("q", params.q);
  if (params.plan !== undefined && params.plan !== "") qs.set("plan", params.plan);
  if (params.status !== undefined && params.status !== "") qs.set("status", params.status);
  if (params.created !== undefined && params.created !== "") qs.set("created", params.created);
  if (params.sort !== undefined && params.sort !== "") qs.set("sort", params.sort);
  if (params.order !== undefined && params.order !== "") qs.set("order", params.order);
  if (params.limit !== undefined) qs.set("limit", String(params.limit));
  if (params.before !== undefined && params.before !== null) qs.set("before", params.before);
  const text = qs.toString();
  return text === "" ? "" : `?${text}`;
}
