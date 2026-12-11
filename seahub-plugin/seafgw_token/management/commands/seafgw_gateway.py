# SPDX-License-Identifier: Apache-2.0
"""Register and manage seafgw gateways.

    python manage.py seafgw_gateway add --name gw1 --cert gw1.crt --ips 10.0.0.5
    python manage.py seafgw_gateway list
    python manage.py seafgw_gateway disable --name gw1
    python manage.py seafgw_gateway enable --name gw1
    python manage.py seafgw_gateway remove --name gw1
    python manage.py seafgw_gateway log [--limit 50]
"""
import hashlib
import ssl

from django.core.management.base import BaseCommand, CommandError

from seafgw_token.models import Gateway, TokenIssueLog


def cert_fingerprint(path):
    with open(path) as f:
        pem = f.read()
    der = ssl.PEM_cert_to_DER_cert(pem)
    return hashlib.sha1(der).hexdigest()


class Command(BaseCommand):
    help = "Manage seafgw gateways that may request user tokens."

    def add_arguments(self, parser):
        parser.add_argument("action", choices=["add", "list", "enable", "disable", "remove", "log"])
        parser.add_argument("--name")
        parser.add_argument("--cert", help="gateway client certificate (PEM)")
        parser.add_argument("--ips", default="", help="comma-separated addresses or networks")
        parser.add_argument("--group-id", type=int, default=0, help="only members of this group")
        parser.add_argument("--limit", type=int, default=50)

    def _get(self, name):
        if not name:
            raise CommandError("--name is required")
        try:
            return Gateway.objects.get(name=name)
        except Gateway.DoesNotExist:
            raise CommandError("no gateway named %s" % name)

    def handle(self, *args, **o):
        a = o["action"]
        if a == "add":
            if not o["name"] or not o["cert"]:
                raise CommandError("--name and --cert are required")
            gw, created = Gateway.objects.update_or_create(
                name=o["name"],
                defaults={
                    "cert_fingerprint": cert_fingerprint(o["cert"]),
                    "allowed_ips": o["ips"],
                    "allowed_group_id": o["group_id"],
                    "enabled": True,
                },
            )
            self.stdout.write("%s gateway %s, fingerprint %s" % ("added" if created else "updated", gw.name, gw.cert_fingerprint))
        elif a == "list":
            for g in Gateway.objects.order_by("name"):
                self.stdout.write(
                    "%s\t%s\tips=%s\tgroup=%s\t%s"
                    % (g.name, g.cert_fingerprint, g.allowed_ips or "*", g.allowed_group_id or "*", "enabled" if g.enabled else "disabled")
                )
        elif a in ("enable", "disable"):
            g = self._get(o["name"])
            g.enabled = a == "enable"
            g.save()
            self.stdout.write("%s %sd" % (g.name, a))
        elif a == "remove":
            self._get(o["name"]).delete()
            self.stdout.write("removed")
        elif a == "log":
            for r in TokenIssueLog.objects.order_by("-created_at")[: o["limit"]]:
                self.stdout.write(
                    "%s\t%s\t%s\t%s\t%s\t%s"
                    % (r.created_at.isoformat(), r.gateway_name, r.username, r.ip, "granted" if r.granted else "denied", r.reason)
                )
