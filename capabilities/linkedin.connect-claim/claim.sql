BEGIN ISOLATION LEVEL READ COMMITTED;
SET LOCAL lock_timeout = '10s';
SET LOCAL statement_timeout = '45s';
SET LOCAL search_path = pg_catalog, public, pg_temp;
SET LOCAL TIME ZONE 'UTC';

-- A separate statement gives later reads a fresh snapshot after waiting for another caller.
-- PostgreSQL advisory locks are database-local, so all scopes in this instance share one lock.
SELECT pg_advisory_xact_lock(hashtextextended('orkestr-linkedin-connect-claim', 0)) AS instance_lock \gset

CREATE TEMP VIEW leads AS
SELECT xr.*, xr.fields->>'outreachStatus' AS outreach_state
FROM public.xrm_records xr
JOIN public.xrm_object_types ot ON ot.id = xr.object_type_id
WHERE ot.slug = 'lead';

CREATE FUNCTION pg_temp.in_scope(fields jsonb, req jsonb) RETURNS boolean
LANGUAGE sql IMMUTABLE AS $$
    SELECT coalesce(
        fields->>'outreachWorkspaceId' = req->>'ws'
        AND fields->>'linkedinAccountAlias' = req->>'alias', false);
$$;

CREATE FUNCTION pg_temp.profile_path(url text, allow_subpath boolean DEFAULT false) RETURNS text
LANGUAGE plpgsql IMMUTABLE STRICT AS $function$
DECLARE
    parts text[];
    slug text;
    piece text;
    decoded bytea := ''::bytea;
BEGIN
    parts := regexp_match(
        regexp_replace(url, '^[[:space:]]+|[[:space:]]+$', '', 'g'),
        $profile_url$^(?:(?:https?://)?(?:[a-z0-9-]+\.)*linkedin\.com)?/in/([^/?#]+)(/[^/?#][^?#]*)?/?(?:[?#].*)?$$profile_url$,
        'i'
    );
    IF parts IS NULL OR (parts[2] IS NOT NULL AND NOT allow_subpath) THEN
        RETURN NULL;
    END IF;
    slug := parts[1];
    IF strpos(slug, '%') > 0 THEN
        FOR piece IN SELECT (regexp_matches(slug, '%[0-9a-fA-F]{2}|.', 'g'))[1] LOOP
            decoded := decoded || CASE WHEN left(piece, 1) = '%' AND length(piece) = 3
                THEN decode(substr(piece, 2), 'hex') ELSE convert_to(piece, 'UTF8') END;
        END LOOP;
        slug := convert_from(decoded, 'UTF8');
    END IF;
    IF slug !~ $profile_slug$^[\w.~-]+$$profile_slug$ OR slug IN ('.', '..') THEN
        RETURN NULL;
    END IF;
    RETURN '/in/' || lower(slug);
EXCEPTION WHEN character_not_in_repertoire OR untranslatable_character THEN
    RETURN NULL;
END;
$function$;

CREATE FUNCTION pg_temp.profile_paths(fields jsonb, allow_subpath boolean DEFAULT false) RETURNS text[]
LANGUAGE sql IMMUTABLE AS $$
    SELECT ARRAY(
        SELECT DISTINCT path
        FROM jsonb_each_text(fields) AS urls(key, value)
        CROSS JOIN LATERAL pg_temp.profile_path(value, allow_subpath) AS path
        WHERE (key IN ('linkedinUrl', 'nativeLinkedinUrl', 'profileUrl', 'publicProfileUrl')
               OR (key LIKE '%Url' AND value ILIKE '%linkedin.com/in/%'))
          AND path IS NOT NULL
    );
$$;

CREATE FUNCTION pg_temp.safe_timestamp(value text) RETURNS timestamptz
LANGUAGE plpgsql STABLE STRICT AS $$
BEGIN
    -- Require an explicit zone and an ISO date so ambiguous legacy strings fail closed.
    IF value !~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt ][0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?([Zz]|[+-][0-9]{2}(:?[0-9]{2})?)$' THEN
        RETURN NULL;
    END IF;
    RETURN value::timestamptz;
EXCEPTION WHEN data_exception THEN
    RETURN NULL;
END;
$$;

CREATE FUNCTION pg_temp.iso_utc(moment timestamptz) RETURNS text
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT to_char(moment AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"');
$$;

CREATE FUNCTION pg_temp.send_timestamp(value text, updated_at timestamptz) RETURNS timestamptz
LANGUAGE sql STABLE STRICT AS $$
    SELECT CASE WHEN value <> '' THEN coalesce(pg_temp.safe_timestamp(value), updated_at) END;
$$;

CREATE FUNCTION pg_temp.caps(req jsonb, as_of timestamptz, pending_id uuid DEFAULT NULL) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    WITH attempts AS (
        SELECT greatest(
            pg_temp.send_timestamp(fields->>'connectionRequestSentAt', updated_at),
            -- Any send outside the pre-contact states uses capacity, including InMail.
            CASE WHEN coalesce(outreach_state, '') NOT IN (
                'planned_connect', 'selected', 'review_required', 'duplicate', 'excluded'
            ) AND NOT starts_with(coalesce(outreach_state, ''), 'research_only')
                THEN pg_temp.send_timestamp(fields->>'sentAt', updated_at) END,
            CASE WHEN id = pending_id THEN as_of
                 WHEN outreach_state IN ('claimed', 'outcome_unknown')
                    THEN coalesce(pg_temp.safe_timestamp(fields->>'claimedAt'), updated_at) END
        ) AS attempted_at
        FROM pg_temp.leads
        WHERE deleted_at IS NULL
    ), windows AS (
        SELECT as_of - interval '24 hours' AS daily_start, as_of - interval '168 hours' AS weekly_start
    ), usage AS (
        SELECT count(*) FILTER (WHERE attempted_at >= daily_start) AS daily_used,
               count(*) FILTER (WHERE attempted_at >= weekly_start) AS weekly_used
        FROM attempts CROSS JOIN windows
    )
    SELECT jsonb_build_object(
        'daily', jsonb_build_object('cap', (req->>'daily_cap')::int, 'used', daily_used,
            'remaining', greatest(0, (req->>'daily_cap')::int - daily_used), 'window_start', pg_temp.iso_utc(daily_start)),
        'weekly', jsonb_build_object('cap', (req->>'weekly_cap')::int, 'used', weekly_used,
            'remaining', greatest(0, (req->>'weekly_cap')::int - weekly_used), 'window_start', pg_temp.iso_utc(weekly_start))
    )
    FROM usage CROSS JOIN windows;
$$;

CREATE FUNCTION pg_temp.duplicate_contact(record_id uuid, profile text) RETURNS boolean
LANGUAGE sql STABLE STRICT AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_temp.leads
        WHERE id <> record_id
          AND deleted_at IS NULL
          AND coalesce(outreach_state, '') NOT IN ('selected', 'review_required', 'duplicate')
          AND NOT starts_with(coalesce(outreach_state, ''), 'research_only')
          AND profile = ANY(pg_temp.profile_paths(fields, true))
    );
$$;

CREATE FUNCTION pg_temp.eligibility(record public.xrm_records, is_lead boolean, req jsonb) RETURNS text[]
LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN record.id IS NULL THEN ARRAY['record_not_found']
        WHEN NOT pg_temp.in_scope(record.fields, req) THEN ARRAY['wrong_scope']
        ELSE array_remove(ARRAY[
        CASE WHEN NOT is_lead THEN 'not_lead' END,
        CASE WHEN record.deleted_at IS NOT NULL THEN 'record_deleted' END,
        CASE WHEN record.fields->>'outreachStatus' IS DISTINCT FROM 'planned_connect' THEN 'not_planned_connect' END,
        CASE WHEN record.fields->>'outreachChannel' IS DISTINCT FROM 'connection_request' THEN 'wrong_channel' END,
        CASE WHEN record.fields->>'approvedAction' IS DISTINCT FROM 'connection_request' THEN 'wrong_approved_action' END,
        CASE WHEN cardinality(pg_temp.profile_paths(record.fields, true)) > 1 THEN 'profile_url_conflict'
             WHEN cardinality(pg_temp.profile_paths(record.fields)) = 0 THEN 'invalid_linkedin_url' END,
        CASE WHEN record.fields->>'qualificationStatus' IS DISTINCT FROM 'qualified' THEN 'not_qualified' END,
        CASE WHEN coalesce(record.fields->>'requiresCanApproval', 'false') <> 'false'
            AND coalesce(record.fields->>'approvedAt', '') !~ '[^[:space:]]' THEN 'approval_missing' END
    ], NULL) END;
$$;

CREATE FUNCTION pg_temp.claim_summary(record_id uuid, fields jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE AS $$
    SELECT jsonb_build_object('id', record_id, 'claimRunId', fields->>'claimRunId', 'claimedAt', fields->>'claimedAt');
$$;

CREATE FUNCTION pg_temp.refuse(code text) RETURNS jsonb
LANGUAGE sql IMMUTABLE AS $$
    SELECT jsonb_build_object('ok', false, 'error', code);
$$;

CREATE FUNCTION pg_temp.route(req jsonb) RETURNS jsonb
LANGUAGE plpgsql AS $$
DECLARE
    op text := req->>'op';
    target_id uuid := (req->>'record_id')::uuid;
    run_id text := req->>'run_id';
    wanted_outcome text := req->>'outcome';
    live boolean := (req->>'live')::boolean;
    as_of timestamptz := statement_timestamp();
    stamp text := pg_temp.iso_utc(as_of);
    target public.xrm_records%ROWTYPE;
    target_profile text;
    is_lead boolean;
    old_state text;
    sent_stamp text;
    cap_usage jsonb;
    open_claims jsonb;
    reasons text[];
    cap_reasons text[];
    summary jsonb;
    change jsonb;
    history jsonb;
    response jsonb;
BEGIN
    IF target_id IS NOT NULL THEN
        IF op = 'status' THEN
            SELECT xr.* INTO target FROM public.xrm_records xr WHERE xr.id = target_id;
        ELSE
            SELECT xr.* INTO target FROM public.xrm_records xr WHERE xr.id = target_id FOR UPDATE OF xr;
        END IF;
        SELECT EXISTS (SELECT 1 FROM public.xrm_object_types WHERE id = target.object_type_id AND slug = 'lead')
        INTO is_lead;
    ELSIF op = 'claim' THEN
        SELECT xr.* INTO target
        FROM public.xrm_records xr
        JOIN public.xrm_object_types ot ON ot.id = xr.object_type_id AND ot.slug = 'lead'
        WHERE xr.deleted_at IS NULL
          AND xr.fields->>'outreachStatus' = 'planned_connect'
          AND pg_temp.in_scope(xr.fields, req)
          AND (req->>'campaign' IS NULL OR xr.fields->>'campaign' = req->>'campaign')
          AND cardinality(pg_temp.eligibility(xr, true, req)) = 0
        ORDER BY pg_temp.duplicate_contact(xr.id, (pg_temp.profile_paths(xr.fields))[1]),
                 xr.created_at, xr.id
        LIMIT 1
        FOR UPDATE OF xr;
        is_lead := target.id IS NOT NULL;
    END IF;

    IF op = 'claim' AND target.id IS NOT NULL AND NOT pg_temp.in_scope(target.fields, req) THEN
        RETURN pg_temp.refuse('wrong_scope') || '{"reasons":["wrong_scope"]}'::jsonb;
    END IF;

    IF op = 'status' OR op = 'claim' THEN
        SELECT coalesce(jsonb_agg(pg_temp.claim_summary(id, fields) ORDER BY fields->>'claimedAt', id), '[]'::jsonb)
        INTO open_claims
        FROM pg_temp.leads
        WHERE outreach_state = 'claimed'
          AND (pg_temp.in_scope(fields, req) OR starts_with(fields->>'claimedBy', req->>'claimed_by_prefix'));
        IF op = 'claim' AND jsonb_array_length(open_claims) > 0 THEN
            RETURN pg_temp.refuse('open_claim_exists') || jsonb_build_object('open_claim', open_claims->0);
        END IF;
        cap_usage := pg_temp.caps(req, as_of);
        cap_reasons := array_remove(ARRAY[
            CASE WHEN (cap_usage#>>'{daily,remaining}')::int = 0 THEN 'daily_cap_reached' END,
            CASE WHEN (cap_usage#>>'{weekly,remaining}')::int = 0 THEN 'weekly_cap_reached' END
        ], NULL);
    END IF;

    IF op <> 'outcome' AND (target_id IS NOT NULL OR target.id IS NOT NULL) THEN
        reasons := pg_temp.eligibility(target, is_lead, req);
        target_profile := (pg_temp.profile_paths(target.fields))[1];
        IF is_lead AND pg_temp.in_scope(target.fields, req)
            AND NOT ('profile_url_conflict' = ANY(reasons))
            AND pg_temp.duplicate_contact(target.id, target_profile) THEN
            reasons := array_append(reasons, 'duplicate_contact');
        END IF;
    END IF;

    IF op = 'status' THEN
        response := jsonb_build_object(
            'ok', true, 'dry_run', true, 'caps', cap_usage, 'open_claims', open_claims,
            'outcome_unknown_holds', (
                SELECT coalesce(jsonb_agg(pg_temp.claim_summary(id, fields) ORDER BY fields->>'claimedAt', id), '[]'::jsonb)
                FROM pg_temp.leads WHERE pg_temp.in_scope(fields, req) AND outreach_state = 'outcome_unknown'
            ),
            'eligible_planned_connect', (
                SELECT count(*) FROM public.xrm_records xr
                JOIN public.xrm_object_types ot ON ot.id = xr.object_type_id AND ot.slug = 'lead'
                WHERE xr.deleted_at IS NULL
                  AND xr.fields->>'outreachStatus' = 'planned_connect'
                  AND pg_temp.in_scope(xr.fields, req)
                  AND cardinality(pg_temp.eligibility(xr, true, req)) = 0
                  AND NOT pg_temp.duplicate_contact(xr.id, (pg_temp.profile_paths(xr.fields))[1])
            )
        );
        IF run_id IS NOT NULL THEN
            response := response || jsonb_build_object('run_records', (
                SELECT coalesce(jsonb_agg(pg_temp.claim_summary(id, fields) || jsonb_build_object(
                    'outreachStatus', outreach_state) ORDER BY id), '[]'::jsonb)
                FROM pg_temp.leads
                WHERE pg_temp.in_scope(fields, req) AND fields->>'claimRunId' = run_id
            ));
        END IF;
        IF target_id IS NOT NULL THEN
            IF reasons <> ARRAY['wrong_scope'] THEN
                IF jsonb_array_length(open_claims) > 0 THEN
                    reasons := array_append(reasons, 'open_claim_exists');
                END IF;
                reasons := reasons || cap_reasons;
            END IF;
            response := response || jsonb_build_object('record', jsonb_build_object(
                'id', target_id, 'eligible', cardinality(reasons) = 0, 'reasons', reasons
            ));
        END IF;
        RETURN response;
    END IF;

    IF op = 'claim' THEN
        IF cardinality(reasons) > 0 THEN
            RETURN pg_temp.refuse(reasons[1]) || jsonb_build_object('reasons', reasons);
        END IF;
        IF cardinality(cap_reasons) > 0 THEN
            RETURN pg_temp.refuse(cap_reasons[1]) || jsonb_build_object('caps', cap_usage, 'reasons', cap_reasons);
        END IF;
        IF target.id IS NULL THEN
            RETURN pg_temp.refuse('no_eligible_lead');
        END IF;

        change := jsonb_build_object('outreachStatus', 'claimed', 'claimedAt', stamp,
            'claimedBy', req->>'claimed_by', 'claimRunId', run_id);
        summary := pg_temp.claim_summary(target.id, change);
        IF live THEN
            UPDATE public.xrm_records
            SET fields = target.fields || change ||
                    CASE WHEN target.fields->>'status' = target.fields->>'outreachStatus'
                        THEN '{"status":"claimed"}'::jsonb ELSE '{}'::jsonb END,
                metadata = target.metadata || jsonb_build_object('lastClaim', summary ||
                    jsonb_build_object('claimedBy', change->>'claimedBy', 'channel', 'connection_request')),
                updated_at = now()
            WHERE id = target.id;
        END IF;
        RETURN jsonb_build_object('ok', true, 'dry_run', NOT live,
            CASE WHEN live THEN 'claimed' ELSE 'would_claim' END, summary || jsonb_build_object(
                'outreachStatus', 'claimed',
                'profile_url', 'https://www.linkedin.com' || target_profile || '/',
                'person_name', coalesce(nullif(target.fields->>'fullName', ''), target.display_name),
                'campaign', target.fields->>'campaign'
            ), 'caps', pg_temp.caps(req, as_of, target.id));
    END IF;

    old_state := target.fields->>'outreachStatus';
    IF target.id IS NULL THEN
        RETURN pg_temp.refuse('record_not_found');
    ELSIF NOT is_lead THEN
        RETURN pg_temp.refuse('not_lead');
    ELSIF NOT pg_temp.in_scope(target.fields, req) THEN
        RETURN pg_temp.refuse('wrong_scope');
    ELSIF target.deleted_at IS NOT NULL AND coalesce(old_state, '') NOT IN ('claimed', 'outcome_unknown') THEN
        RETURN pg_temp.refuse('record_deleted');
    ELSIF target.fields->>'claimRunId' IS DISTINCT FROM run_id THEN
        RETURN pg_temp.refuse('run_mismatch');
    END IF;

    response := jsonb_build_object('ok', true, 'dry_run', NOT live, 'id', target.id,
        'claimRunId', run_id, 'outcome', wanted_outcome);
    IF old_state = wanted_outcome THEN
        RETURN response || '{"idempotent":true}'::jsonb;
    END IF;
    IF old_state IS DISTINCT FROM 'claimed' AND old_state IS DISTINCT FROM 'outcome_unknown' THEN
        RETURN pg_temp.refuse('transition_refused');
    END IF;
    IF wanted_outcome = 'invited_connect' AND NOT (req->>'pending_verified')::boolean THEN
        RETURN pg_temp.refuse('pending_not_verified');
    END IF;

    change := jsonb_build_object('outcome', wanted_outcome, 'outcomeAt', stamp, 'outcomeRunId', run_id,
        'outcomeReason', req->>'reason', 'outcomeEvidence', req->>'evidence');
    IF live THEN
        sent_stamp := CASE WHEN old_state = 'outcome_unknown' THEN target.fields->>'claimedAt' ELSE stamp END;
        SELECT coalesce(jsonb_agg(event ORDER BY position), '[]'::jsonb) INTO history
        FROM (
            SELECT event, position FROM jsonb_array_elements(
                CASE WHEN jsonb_typeof(target.metadata->'outcomeHistory') = 'array'
                    THEN target.metadata->'outcomeHistory' ELSE '[]'::jsonb END
            ) WITH ORDINALITY AS h(event, position)
            ORDER BY position DESC LIMIT 19
        ) recent;

        UPDATE public.xrm_records
        SET fields = target.fields || change || jsonb_build_object('outreachStatus', wanted_outcome) ||
                CASE WHEN target.fields->>'status' = old_state
                    THEN jsonb_build_object('status', wanted_outcome) ELSE '{}'::jsonb END ||
                CASE wanted_outcome
                    WHEN 'invited_connect' THEN jsonb_build_object('sentAt', sent_stamp, 'connectionRequestSentAt', sent_stamp)
                    WHEN 'outcome_unknown' THEN jsonb_build_object('outcomeUnknownAt', stamp)
                    WHEN 'failed' THEN jsonb_build_object('failedAt', stamp)
                END,
            metadata = target.metadata || jsonb_build_object('outcomeHistory', history || jsonb_build_array(change)),
            updated_at = now()
        WHERE id = target.id;
    END IF;
    RETURN response || '{"idempotent":false}'::jsonb;
END;
$$;

SELECT pg_temp.route(convert_from(decode(:'request_hex', 'hex'), 'UTF8')::jsonb);
\if :live
COMMIT;
\else
ROLLBACK;
\endif
