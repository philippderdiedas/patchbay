-- Voice service apps (AudioSocket) may call external numbers through the call API with their own
-- dialling permissions (apps.config: "classes", "outbound_did_id"), like a person: the call goes
-- through sub-outbound and the dial rules. Never emergency calls: the class is dropped here, so a
-- hand-edited config cannot add it either.
CREATE VIEW app_caller AS
 SELECT a.id,
    array_to_string(ARRAY(
        SELECT DISTINCT c.key FROM route_classes c
         WHERE c.key <> 'emergency'
           AND c.key IN (SELECT jsonb_array_elements_text(COALESCE(a.config -> 'classes', '[]'::jsonb)))
         ORDER BY c.key), '-') AS classes,
    COALESCE(d.e164, '') AS did
   FROM apps a
     LEFT JOIN dids d ON d.id::text = (a.config ->> 'outbound_did_id')
  WHERE a.kind = 'audiosocket' AND a.owner_user_id IS NULL AND a.enabled AND a.deleted_at IS NULL;
GRANT SELECT ON TABLE app_caller TO asterisk;
GRANT SELECT ON TABLE app_caller TO pbxweb;

-- daily limit of external API calls: counted in the audit log (actor app:<number>)
CREATE INDEX IF NOT EXISTS audit_log_actor_action_at ON audit_log (actor, action, at);
