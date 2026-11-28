-- IAX trunks: how the peer's address is known.
--   static   host fixed, IP access list (as before)
--   register the peer has a fixed address, we register there (register => in iax.conf), e.g. this
--            PBX behind a changing IP
--   dynamic  the peer registers here (host = dynamic, no IP list; login and secret only)
ALTER TABLE trunks
    ADD COLUMN iax_mode text NOT NULL DEFAULT 'static' CHECK (iax_mode IN ('static', 'register', 'dynamic'));

-- Inbound rules of a trunk: digits cut off the front before the number is used (e.g. a peer that
-- dials our 206XXXX: match 206, strip 3 -> internal XXXX). Like strip_digits of the dial rules.
ALTER TABLE trunk_inbound_rules
    ADD COLUMN strip_digits smallint NOT NULL DEFAULT 0 CHECK (strip_digits BETWEEN 0 AND 10);

-- Dial rules: digits put in front of the caller's own extension when the call goes out over an IAX
-- trunk (peers that expect our numbers with a prefix, e.g. 206XXXX). Empty: the bare extension, the
-- peer puts its prefix for us in front (Patchbay's default).
ALTER TABLE outbound_routes
    ADD COLUMN cid_prefix text NOT NULL DEFAULT '' CHECK (cid_prefix ~ '^[0-9]{0,8}$');

-- One live trunk per Asterisk name (now that IAX trunks can choose it, "Login of the peer here").
CREATE UNIQUE INDEX trunks_asterisk_ref_live ON trunks (asterisk_ref) WHERE deleted_at IS NULL;
