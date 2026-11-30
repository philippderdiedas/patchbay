-- One permission model for the apps that place calls (voice service, dial-through without prefix):
-- internal kinds (person, group, ivr, app), an optional list of persons, dialling classes, caller
-- ID, external calls per day. Voice service apps so far called persons only: they keep that.
UPDATE apps SET config = jsonb_set(config, '{kinds}', '["person"]'::jsonb)
 WHERE kind = 'audiosocket' AND NOT (config ? 'kinds');

-- app_caller: new last column "persons", the extensions of the listed persons ("1000-1001"; empty:
-- no list, every person) for the dialplan
DROP VIEW app_caller;
CREATE VIEW app_caller AS
 SELECT a.id,
    array_to_string(ARRAY(
        SELECT DISTINCT c.key FROM route_classes c
         WHERE c.key <> 'emergency'
           AND c.key IN (SELECT jsonb_array_elements_text(COALESCE(a.config -> 'classes', '[]'::jsonb)))
         ORDER BY c.key), '-') AS classes,
    COALESCE(d.e164, '') AS did,
    a.number,
    array_to_string(ARRAY(
        SELECT k FROM unnest(ARRAY['person', 'group', 'ivr', 'app']) k
         WHERE k IN (SELECT jsonb_array_elements_text(COALESCE(a.config -> 'kinds', '[]'::jsonb)))), '-') AS kinds,
    LEAST(GREATEST(COALESCE((a.config ->> 'daily_limit')::integer, 50), 1), 1000) AS daily_limit,
    CASE WHEN jsonb_typeof(a.config -> 'target_users') IS DISTINCT FROM 'array' THEN ''
         WHEN jsonb_array_length(a.config -> 'target_users') = 0 THEN ''
         -- a list whose persons are all gone must not turn into "every person"
         ELSE COALESCE(NULLIF(array_to_string(ARRAY(
             SELECT u.extension::text FROM users u
              WHERE u.deleted_at IS NULL
                AND u.id::text IN (SELECT jsonb_array_elements_text(a.config -> 'target_users'))
              ORDER BY u.extension), '-'), ''), '0')
    END AS persons
   FROM apps a
     LEFT JOIN dids d ON d.id::text = (a.config ->> 'outbound_did_id')
  WHERE a.kind IN ('audiosocket', 'gateway') AND a.owner_user_id IS NULL AND a.enabled AND a.deleted_at IS NULL;
GRANT SELECT ON TABLE app_caller TO asterisk;
GRANT SELECT ON TABLE app_caller TO pbxweb;
