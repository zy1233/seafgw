# SPDX-License-Identifier: Apache-2.0
import ipaddress

from django.db import models


def normalize_fingerprint(fp):
    """'AB:CD:..' or 'abcd..' -> 'abcd..' (hex, lower case)."""
    return (fp or "").replace(":", "").strip().lower()


class Gateway(models.Model):
    """A seafgw gateway that may request tokens for users."""

    name = models.CharField(max_length=30, unique=True)
    # SHA-1 of the client certificate (DER), as nginx $ssl_client_fingerprint.
    cert_fingerprint = models.CharField(max_length=64, unique=True)
    # Comma-separated addresses or networks; empty means any.
    allowed_ips = models.TextField(blank=True, default="")
    # Only members of this Seafile group get tokens; 0 means all users.
    allowed_group_id = models.IntegerField(default=0)
    enabled = models.BooleanField(default=True)
    created_at = models.DateTimeField(auto_now_add=True)

    class Meta:
        db_table = "seafgw_gateway"

    def ip_allowed(self, ip):
        nets = [n.strip() for n in self.allowed_ips.split(",") if n.strip()]
        if not nets:
            return True
        try:
            addr = ipaddress.ip_address(ip)
        except ValueError:
            return False
        for n in nets:
            try:
                if addr in ipaddress.ip_network(n, strict=False):
                    return True
            except ValueError:
                continue
        return False

    def device_name(self):
        return ("seafgw@" + self.name)[:40]


class TokenIssueLog(models.Model):
    """Audit log: one row per token request."""

    gateway_name = models.CharField(max_length=30)
    username = models.CharField(max_length=255)
    ip = models.CharField(max_length=64)
    granted = models.BooleanField()
    reason = models.CharField(max_length=255, blank=True, default="")
    created_at = models.DateTimeField(auto_now_add=True, db_index=True)

    class Meta:
        db_table = "seafgw_token_log"
