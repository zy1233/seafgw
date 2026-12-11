# SPDX-License-Identifier: Apache-2.0
from django.apps import AppConfig


class SeafgwTokenConfig(AppConfig):
    name = "seafgw_token"
    label = "seafgw_token"
    verbose_name = "seafgw gateway tokens"
    default_auto_field = "django.db.models.AutoField"
