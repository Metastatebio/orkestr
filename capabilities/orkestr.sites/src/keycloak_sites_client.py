#!/usr/bin/python3 -I -S -B
"""The Keycloak side of the Orkestr Sites sign-in. Root only, idempotent.
Sets up client `orkestr-sites` and its owner role in realm `orkestr`, then writes the oauth2-proxy
files for oauth2-proxy-orkestr-sites.service. Never prints a password, token, secret or user id.
"""

#   sudo python3 -I -S -B ops/orkestr-sites/keycloak_sites_client.py [--dry-run]
#
# In realm `orkestr` (the identity provider of the Orkestr web sign-in):
#   - confidential client `orkestr-sites`: standard flow only with PKCE S256, one redirect URI
#     (https://sites.orkestr.de/_sites_sso/callback), the same browser sign-in flow as the web sign-in client;
#   - client role `orkestr-sites:owner`, given to the one user who holds the web sign-in's owner role;
#   - an audience mapper so the access token names the client (oauth2-proxy checks it).
# Then writes the oauth2-proxy files for oauth2-proxy-orkestr-sites.service (root 0600, never printed):
#   /etc/oauth2-proxy/orkestr-sites-sso.client-secret  the client secret
#   /etc/oauth2-proxy/orkestr-sites-sso.cookie-secret  32 random bytes, base64url (kept if present)
#   /etc/oauth2-proxy/orkestr-sites-sso.allowed-emails copied from the web sign-in's allowed-emails (the same identity)
#
# Admin access: the master-realm admin in /etc/cue/cue-keycloak.env (CUE_KEYCLOAK_ADMIN, CUE_KEYCLOAK_ADMIN_PASSWORD).
# Never prints a password, token, client secret or user id.

import base64
import json
import os
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request

ADMIN_ENV = "/etc/cue/cue-keycloak.env"
ADMIN_BASE = "https://auth.cue.orkestr.de"
REALM = "orkestr"
SSO_CLIENT = "orkestr-v2-sso"
CLIENT = "orkestr-sites"
SIGN_IN = "https://sites.orkestr.de"
REDIRECTS = [SIGN_IN + "/_sites_sso/callback"]
DIR = "/etc/oauth2-proxy"
CLIENT_SECRET = DIR + "/orkestr-sites-sso.client-secret"
COOKIE_SECRET = DIR + "/orkestr-sites-sso.cookie-secret"
ALLOWED = DIR + "/orkestr-sites-sso.allowed-emails"
SSO_ALLOWED = DIR + "/orkestr-v2-sso.allowed-emails"


class Refused(Exception):
    pass


def private_file(path):
    st = os.lstat(path)
    if not stat.S_ISREG(st.st_mode) or st.st_uid != 0 or st.st_mode & 0o077:
        raise Refused("file_unsafe:" + os.path.basename(path))
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def env_file(path):
    values = {}
    for line in private_file(path).splitlines():
        key, sep, value = line.strip().partition("=")
        if sep and not key.startswith("#"):
            values[key.strip()] = value.strip().strip('"').strip("'")
    return values


def request(method, url, token=None, body=None, form=None):
    headers = {"Accept": "application/json"}
    data = None
    if form is not None:
        data = urllib.parse.urlencode(form).encode()
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    elif body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = "Bearer " + token
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            payload = resp.read()
            return resp.status, (json.loads(payload) if payload else None)
    except urllib.error.HTTPError as exc:
        return exc.code, None
    except (OSError, ValueError):
        raise Refused("keycloak_unreachable")


def need(status, ok, code):
    if status not in ok:
        raise Refused(f"{code}_{status}")


def write_private(path, text, keep=False):
    if keep and os.path.exists(path):
        private_file(path)  # custody check only
        return "kept"
    tmp = f"{path}.{os.getpid()}.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        handle.write(text)
        handle.flush()
        os.fsync(handle.fileno())
    os.chown(tmp, 0, 0)
    os.replace(tmp, path)
    return "written"


def main(argv):
    dry = "--dry-run" in argv
    if os.geteuid() != 0:
        raise Refused("must_run_as_root")
    allowed = private_file(SSO_ALLOWED)
    if not allowed.strip():
        raise Refused("sso_allowed_emails_empty")
    admin = env_file(ADMIN_ENV)
    status, body = request("POST", f"{ADMIN_BASE}/realms/master/protocol/openid-connect/token", form={
        "grant_type": "password", "client_id": "admin-cli",
        "username": admin.get("CUE_KEYCLOAK_ADMIN", ""), "password": admin.get("CUE_KEYCLOAK_ADMIN_PASSWORD", "")})
    admin = None
    need(status, (200,), "admin_login")
    token = body["access_token"]
    api = f"{ADMIN_BASE}/admin/realms/{REALM}"
    steps = {}

    status, found = request("GET", f"{api}/clients?clientId={SSO_CLIENT}", token)
    need(status, (200,), "sso_client")
    if len(found or []) != 1:
        raise Refused("sso_client_not_unique")
    sso = found[0]
    browser_flow = (sso.get("authenticationFlowBindingOverrides") or {}).get("browser")
    status, owners = request("GET", f"{api}/clients/{sso['id']}/roles/owner/users", token)
    need(status, (200,), "sso_owner_role")
    if len(owners or []) != 1:
        raise Refused("owner_user_not_unique")
    owner = owners[0]["id"]

    wanted = {"clientId": CLIENT, "name": "Orkestr Sites (owner sign-in)", "protocol": "openid-connect",
              "enabled": True, "publicClient": False, "clientAuthenticatorType": "client-secret",
              "standardFlowEnabled": True, "directAccessGrantsEnabled": False, "implicitFlowEnabled": False,
              "serviceAccountsEnabled": False, "redirectUris": REDIRECTS, "webOrigins": [],
              "rootUrl": "", "baseUrl": "", "fullScopeAllowed": False, "frontchannelLogout": False,
              "attributes": {"pkce.code.challenge.method": "S256", "post.logout.redirect.uris": SIGN_IN + "/",
                             "backchannel.logout.session.required": "true",
                             "oauth2.device.authorization.grant.enabled": "false", "oidc.ciba.grant.enabled": "false"}}
    if browser_flow:
        wanted["authenticationFlowBindingOverrides"] = {"browser": browser_flow}
    status, found = request("GET", f"{api}/clients?clientId={CLIENT}", token)
    need(status, (200,), "client_lookup")
    if dry:
        print(json.dumps({"ok": True, "dry_run": True, "client_exists": bool(found), "owner_found": True,
                          "browser_flow_override": bool(browser_flow), "redirects": REDIRECTS}))
        return 0
    if not found:
        status, _ = request("POST", f"{api}/clients", token, wanted)
        need(status, (201,), "client_create")
        steps["client"] = "created"
        status, found = request("GET", f"{api}/clients?clientId={CLIENT}", token)
        need(status, (200,), "client_lookup")
    else:
        merged = {**found[0], **wanted, "attributes": {**(found[0].get("attributes") or {}), **wanted["attributes"]}}
        status, _ = request("PUT", f"{api}/clients/{found[0]['id']}", token, merged)
        need(status, (204,), "client_update")
        steps["client"] = "updated"
    client_id = found[0]["id"]

    status, role = request("GET", f"{api}/clients/{client_id}/roles/owner", token)
    if status == 404:
        status, _ = request("POST", f"{api}/clients/{client_id}/roles", token,
                            {"name": "owner", "description": "The Orkestr owner (ORK-834)"})
        need(status, (201,), "role_create")
        status, role = request("GET", f"{api}/clients/{client_id}/roles/owner", token)
    need(status, (200,), "role_lookup")

    status, mappers = request("GET", f"{api}/clients/{client_id}/protocol-mappers/models", token)
    need(status, (200,), "mapper_lookup")
    if not any(m.get("name") == "aud-orkestr-sites" for m in mappers or []):
        status, _ = request("POST", f"{api}/clients/{client_id}/protocol-mappers/models", token, {
            "name": "aud-orkestr-sites", "protocol": "openid-connect", "protocolMapper": "oidc-audience-mapper",
            "config": {"included.client.audience": CLIENT, "id.token.claim": "false", "access.token.claim": "true",
                       "introspection.token.claim": "true"}})
        need(status, (201,), "mapper_create")
        steps["mapper"] = "created"

    status, _ = request("POST", f"{api}/users/{owner}/role-mappings/clients/{client_id}", token,
                        [{"id": role["id"], "name": role["name"]}])
    need(status, (204,), "role_assign")
    status, holders = request("GET", f"{api}/clients/{client_id}/roles/owner/users", token)
    need(status, (200,), "role_holders")
    if [h.get("id") for h in holders or []] != [owner]:
        raise Refused("owner_role_holders_unexpected")
    status, secret = request("GET", f"{api}/clients/{client_id}/client-secret", token)
    need(status, (200,), "client_secret")
    token = None
    files = {"client_secret": write_private(CLIENT_SECRET, secret["value"]),
             "cookie_secret": write_private(COOKIE_SECRET, base64.urlsafe_b64encode(os.urandom(32)).decode(), keep=True),
             "allowed_emails": write_private(ALLOWED, allowed)}
    secret = allowed = None
    print(json.dumps({"ok": True, "realm": REALM, "client": CLIENT, **steps,
                      "role": "owner assigned to the V2 owner only", "files": files,
                      "next": "systemctl restart oauth2-proxy-orkestr-sites"}))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except Refused as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        sys.exit(1)
