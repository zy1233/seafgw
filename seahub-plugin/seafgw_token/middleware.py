# SPDX-License-Identifier: Apache-2.0
"""Serves POST /api/v2.1/seafgw/user-token/ for registered gateways.

seahub has no hook to add URLs from a plugin, so a middleware answers this
one path. The request must come through the nginx location that checks the
gateway's TLS client certificate. That location sets four headers and
overwrites any value the client sent:

    X-Seafgw-Proxy-Secret       shared secret (SEAFGW_PROXY_SECRET)
    X-SSL-Client-Verify         $ssl_client_verify
    X-SSL-Client-Fingerprint    $ssl_client_fingerprint (SHA-1)
    X-Seafgw-Client-IP          $remote_addr

The secret proves that the headers come from that location and not from a
client that wrote them itself.
"""
import hashlib
import hmac
import json
import logging

from django.conf import settings
from django.http import JsonResponse

from .models import Gateway, TokenIssueLog, normalize_fingerprint

logger = logging.getLogger(__name__)

TOKEN_PATH = getattr(settings, "SEAFGW_TOKEN_PATH", "/api/v2.1/seafgw/user-token/")


def _setting(name, default):
    return getattr(settings, name, default)


def _deny(status, msg, gw_name="", username="", ip=""):
    if gw_name or username:
        TokenIssueLog.objects.create(gateway_name=gw_name, username=username, ip=ip, granted=False, reason=msg[:255])
    logger.warning("seafgw token denied: gateway=%s user=%s ip=%s: %s", gw_name, username, ip, msg)
    return JsonResponse({"error_msg": msg}, status=status)


def _resolve_user(login):
    """Seafile 11 and later keep users under an internal id
    (xxx@auth.local). The gateway sends the login name or e-mail address;
    convert it the same way the seahub login does."""
    from seahub.profile.models import Profile

    return Profile.objects.convert_login_str_to_username(login)


def _user_ok(username):
    from seahub.base.accounts import User

    try:
        u = User.objects.get(email=username)
    except User.DoesNotExist:
        return False, "user not found"
    if not u.is_active:
        return False, "user is not active"
    return True, ""


def _in_group(group_id, username):
    from seaserv import ccnet_api

    return bool(ccnet_api.is_group_user(group_id, username))


def issue_token(request):
    secret = _setting("SEAFGW_PROXY_SECRET", "")
    got = request.META.get("HTTP_X_SEAFGW_PROXY_SECRET", "")
    if not secret or not hmac.compare_digest(secret.encode(), got.encode()):
        return _deny(403, "request did not come through the gateway proxy")
    if request.META.get("HTTP_X_SSL_CLIENT_VERIFY", "") != "SUCCESS":
        return _deny(403, "no valid client certificate")
    ip = request.META.get(_setting("SEAFGW_CLIENT_IP_HEADER", "HTTP_X_SEAFGW_CLIENT_IP"), "") or request.META.get(
        "REMOTE_ADDR", ""
    )
    fp = normalize_fingerprint(request.META.get("HTTP_X_SSL_CLIENT_FINGERPRINT", ""))
    gw = Gateway.objects.filter(cert_fingerprint=fp).first() if fp else None
    if gw is None:
        return _deny(403, "unknown gateway certificate", ip=ip)
    if not gw.enabled:
        return _deny(403, "gateway is disabled", gw.name, ip=ip)
    if not gw.ip_allowed(ip):
        return _deny(403, "source address not allowed", gw.name, ip=ip)

    try:
        body = json.loads(request.body or b"{}")
    except ValueError:
        return _deny(400, "body is not JSON", gw.name, ip=ip)
    login = (body.get("username") or "").strip().lower()
    if not login:
        return _deny(400, "username missing", gw.name, ip=ip)
    username = _resolve_user(login)
    ok, why = _user_ok(username)
    if not ok:
        return _deny(404 if why == "user not found" else 403, why, gw.name, username, ip)
    if gw.allowed_group_id and not _in_group(gw.allowed_group_id, username):
        return _deny(403, "user is not in the allowed group", gw.name, username, ip)

    from seahub.api2.models import TokenV2

    device_id = hashlib.sha1(("seafgw:" + gw.name).encode()).hexdigest()
    client_version = str(body.get("client_version") or "seafgw")[:16]
    token = TokenV2.objects.get_or_create_token(
        username, "linux", device_id, gw.device_name(), client_version, "", ip
    )
    TokenIssueLog.objects.create(gateway_name=gw.name, username=username, ip=ip, granted=True)
    logger.info("seafgw token issued: gateway=%s user=%s ip=%s", gw.name, username, ip)
    return JsonResponse({"token": token.key, "username": username, "device_name": gw.device_name()})


class SeafgwTokenMiddleware:
    def __init__(self, get_response):
        self.get_response = get_response

    def __call__(self, request):
        if request.path == TOKEN_PATH:
            if request.method != "POST":
                return JsonResponse({"error_msg": "method not allowed"}, status=405)
            try:
                return issue_token(request)
            except Exception:  # never leak details to the caller
                logger.exception("seafgw token request failed")
                return JsonResponse({"error_msg": "internal error"}, status=500)
        return self.get_response(request)
