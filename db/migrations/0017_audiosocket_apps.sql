-- AudioSocket apps (organization apps): an external voice service (e.g. a voice bot) gets calls to
-- the app's number as an AudioSocket stream, and may start calls to persons through the app call
-- API (POST /api/v1/apps/<id>/calls) with the app's own token. The service needs no AMI/ARI access:
-- Patchbay places the call itself, so it can only reach what the app allows (internal persons).

ALTER TABLE apps DROP CONSTRAINT apps_kind_check;
ALTER TABLE apps ADD CONSTRAINT apps_kind_check CHECK (kind = ANY (ARRAY['conference', 'music', 'announcement', 'echo', 'alias', 'clock', 'group', 'script', 'gateway', 'audiosocket']));
ALTER TABLE apps ADD CONSTRAINT apps_audiosocket_company CHECK (kind <> 'audiosocket' OR owner_user_id IS NULL);

-- one API token per app, stored as SHA-256 (the token itself is shown once)
CREATE TABLE app_api_tokens (
    app_id integer PRIMARY KEY REFERENCES apps(id) ON DELETE CASCADE,
    token_sha256 text NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz
);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE app_api_tokens TO pbxweb;

-- app_dialplan: new last column "audio" (AudioSocket codec: slin16 or slin)
CREATE OR REPLACE VIEW app_dialplan AS
 SELECT a.id,
    a.number,
    a.kind,
    COALESCE((a.config ->> 'pin'::text), ''::text) AS pin,
    COALESCE((a.config ->> 'admin_pin'::text), ''::text) AS admin_pin,
    COALESCE(((a.config ->> 'max_members'::text))::integer, 20) AS max_members,
        CASE
            WHEN (EXISTS ( SELECT 1
               FROM app_media m
              WHERE (m.app_id = a.id))) THEN ('app'::text || a.id)
            ELSE 'default'::text
        END AS moh_class,
    COALESCE(( SELECT ('pbx/'::text || m.sound_id)
           FROM app_media m
          WHERE (m.app_id = a.id)
          ORDER BY m."position"
         LIMIT 1), ''::text) AS sound_file,
    COALESCE(((a.config ->> 'repeat'::text))::integer, 1) AS repeat,
    COALESCE((a.config ->> 'target'::text), ''::text) AS target,
    btrim(regexp_replace(a.name, '[[:cntrl:][:space:]",\\]+', ' ', 'g')) AS name,
    CASE WHEN (a.config ->> 'codec'::text) = 'slin'::text THEN 'slin'::text ELSE 'slin16'::text END AS audio
   FROM (apps a
     LEFT JOIN users u ON ((u.id = a.owner_user_id)))
  WHERE (a.enabled AND (a.deleted_at IS NULL) AND ((a.owner_user_id IS NULL) OR ((a.kind <> 'gateway'::text) AND u.enabled AND (u.deleted_at IS NULL) AND (a.kind = ANY (COALESCE(string_to_array(( SELECT settings.value
           FROM settings
          WHERE (settings.key = 'user_app_kinds'::text)), ','::text), ARRAY[a.kind]))))));
