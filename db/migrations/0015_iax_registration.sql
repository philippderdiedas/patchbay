-- IAX trunks: how the peer's address is known.
--   static   host fixed, IP access list (as before)
--   register the peer has a fixed address, we register there (register => in iax.conf), e.g. this
--            PBX behind a changing IP
--   dynamic  the peer registers here (host = dynamic, no IP list; login and secret only)
ALTER TABLE trunks
    ADD COLUMN iax_mode text NOT NULL DEFAULT 'static' CHECK (iax_mode IN ('static', 'register', 'dynamic'));
