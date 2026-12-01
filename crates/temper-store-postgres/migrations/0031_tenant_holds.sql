-- A tenant's write hold (temper-server state::write_holds): at most one row
-- per tenant, read at boot so a restarted server stays held until `until`,
-- an RFC 3339 time.
CREATE TABLE IF NOT EXISTS tenant_holds (
    tenant   TEXT PRIMARY KEY,
    hold_key TEXT NOT NULL,
    since    TEXT NOT NULL,
    until    TEXT NOT NULL,
    reason   TEXT NOT NULL
);

ALTER TABLE tenant_holds ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON tenant_holds; -- additive-ok: replaced by the identical policy on the next line; this table is new
CREATE POLICY tenant_isolation ON tenant_holds USING (tenant = current_setting('app.current_tenant', true));
