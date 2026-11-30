-- Dial-throughs (gateway) without a prefix: the caller enters any number after the PIN (which may
-- now be empty); 4-digit internal numbers go to the allowed kinds (apps.config "kinds"), everything
-- else through sub-outbound with the app's own dialling classes, caller ID and daily limit, like a
-- voice service app's API calls (0018). app_caller now covers both kinds and also returns the app's
-- number (the caller's extension in sub-outbound), the internal kinds and the daily limit.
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
    LEAST(GREATEST(COALESCE((a.config ->> 'daily_limit')::integer, 50), 1), 1000) AS daily_limit
   FROM apps a
     LEFT JOIN dids d ON d.id::text = (a.config ->> 'outbound_did_id')
  WHERE a.kind IN ('audiosocket', 'gateway') AND a.owner_user_id IS NULL AND a.enabled AND a.deleted_at IS NULL;
GRANT SELECT ON TABLE app_caller TO asterisk;
GRANT SELECT ON TABLE app_caller TO pbxweb;
