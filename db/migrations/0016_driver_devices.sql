-- Driver devices: phones Asterisk reaches through another channel driver than Patchbay's PJSIP
-- (SCCP, DAHDI, Unistim …; the site configures and loads the driver itself, config/asterisk).
-- Patchbay knows how to dial one (driver_dial, e.g. SCCP/1000) and recognises its calls by the
-- channel name ("SCCP/1000-0000001a": the dial string and "-"). No SIP account, not in the PJSIP
-- views; the key (sip_username) and ha1 are random placeholders, as for mobile phones.
-- Not the drivers whose channels others or Patchbay itself create: a "device" PJSIP/sipgate or
-- IAX2/site100 would take over the calls of a trunk, Local/… could reach any context (check below,
-- case-insensitive; every other driver is allowed, e.g. SCCP, DAHDI, USTM, MGCP, OOH323, Dongle).
-- No "-" or "/" after the technology (channel names are "<tech>/<resource>-<call id>", e.g.
-- SCCP/1000-0000001a). Matching ignores case (patchbay-web writes known drivers in their usual case).

ALTER TYPE device_type ADD VALUE IF NOT EXISTS 'driver';

-- The new enum value must not be used in this transaction, hence type::text below (as in 0004).
ALTER TABLE devices ADD COLUMN driver_dial text
    CONSTRAINT devices_driver_dial_check CHECK (
        driver_dial ~ '^[A-Za-z][A-Za-z0-9_]{0,19}/[A-Za-z0-9_.:@+]{1,60}$'
        AND lower(split_part(driver_dial, '/', 1)) NOT IN (
            'pjsip', 'sip', 'iax2', 'local', 'message', 'audiosocket', 'websocket', 'unicastrtp',
            'multicastrtp', 'announcer', 'cbann', 'cbrec', 'bridge', 'recorder', 'console', 'surrogate',
            'snoop', 'motif'));
ALTER TABLE devices ADD CONSTRAINT devices_driver_check CHECK ((type::text = 'driver') = (driver_dial IS NOT NULL));
CREATE UNIQUE INDEX devices_driver_dial_live ON devices (lower(driver_dial)) WHERE deleted_at IS NULL;

-- how to dial a device: its driver's dial string, or PJSIP/<key>
CREATE OR REPLACE VIEW active_devices AS
SELECT d.id,
    d.user_id,
    d.number,
    d.label,
    d.type,
    d.managed_by,
    d.sip_username,
    d.ha1,
    d.transport,
    d.enabled,
    d.ring,
    d.ring_delay_s,
    d.ring_order,
    d.created_at,
    d.deleted_at,
    d.srtp,
    u.extension,
    u.display_name,
    u.language,
    u.pickup_group,
    d.contact_uri,
        CASE
            WHEN d.type::text = 'driver'::text THEN d.driver_dial
            ELSE 'PJSIP/'::text || d.sip_username
        END AS dial
   FROM devices d
     JOIN users u ON u.id = d.user_id
  WHERE d.enabled AND d.deleted_at IS NULL AND u.enabled AND u.phone_allowed AND u.deleted_at IS NULL AND d.type::text <> 'mobile'::text;

-- SIP devices only: Asterisk must not create SIP accounts for driver devices
CREATE OR REPLACE VIEW ps_aors AS
SELECT sip_username AS id,
    1 AS max_contacts,
    'yes'::text AS remove_existing,
        CASE
            WHEN contact_uri IS NULL THEN 60
            ELSE 0
        END AS qualify_frequency,
    format('%s@pbx'::text, extension) AS mailboxes,
    contact_uri AS contact
   FROM active_devices
  WHERE active_devices.type::text <> 'driver'::text;

CREATE OR REPLACE VIEW ps_auths AS
SELECT sip_username AS id,
    'digest'::text AS auth_type,
    sip_username AS username,
    ( SELECT settings.value
           FROM settings
          WHERE settings.key = 'sip_realm'::text) AS realm,
    'md5:'::text || ha1 AS password_digest
   FROM active_devices
  WHERE active_devices.type::text <> 'driver'::text;

CREATE OR REPLACE VIEW ps_endpoints AS
SELECT sip_username AS id,
    'transport-'::text || transport::text AS transport,
    sip_username AS aors,
    sip_username AS auth,
    'from-device'::text AS context,
    'all'::text AS disallow,
        CASE
            WHEN type = 'linphone'::device_type THEN 'opus,g722,alaw,h264,vp8'::text
            ELSE 'g722,alaw,opus,h264,vp8'::text
        END AS allow,
    format('"%s" <%s>'::text, replace(display_name, '"'::text, ''::text), extension) AS callerid,
        CASE srtp
            WHEN 'off'::text THEN 'no'::text
            ELSE 'sdes'::text
        END AS media_encryption,
        CASE srtp
            WHEN 'optional'::text THEN 'yes'::text
            ELSE 'no'::text
        END AS media_encryption_optimistic,
        CASE
            WHEN transport::text = 'tls'::text THEN 'acl-devices-tls'::text
            ELSE 'acl-devices-udp'::text
        END AS acl,
    'rfc4733'::text AS dtmf_mode,
    language,
    'yes'::text AS rtp_symmetric,
    'yes'::text AS force_rport,
    'yes'::text AS rewrite_contact,
    'no'::text AS direct_media,
    'yes'::text AS allow_subscribe,
    'hints'::text AS subscribe_context,
    'yes'::text AS send_pai,
    'yes'::text AS trust_id_outbound,
    format('%s@pbx'::text, extension) AS mailboxes,
    pickup_group AS named_call_group,
    pickup_group AS named_pickup_group,
    format('PBX_USER_EXT=%s'::text, extension) AS set_var,
    COALESCE(( SELECT 'pl'::text || p.id
           FROM moh_playlists p
          WHERE p.owner_user_id = d.user_id AND (EXISTS ( SELECT 1
                   FROM moh_media m
                  WHERE m.playlist_id = p.id)) AND (EXISTS ( SELECT 1
                   FROM settings s
                  WHERE s.key = 'user_moh'::text AND s.value = 'true'::text))), 'default'::text) AS moh_suggest,
    'yes'::text AS mwi_subscribe_replaces_unsolicited,
    'prefer: configured, operation: intersect, keep: first, transcode: allow'::text AS codec_prefs_incoming_offer
   FROM active_devices d
  WHERE d.type::text <> 'driver'::text;
