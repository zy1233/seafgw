# SPDX-License-Identifier: Apache-2.0
from django.db import migrations, models


class Migration(migrations.Migration):

    initial = True
    dependencies = []

    operations = [
        migrations.CreateModel(
            name="Gateway",
            fields=[
                ("id", models.AutoField(auto_created=True, primary_key=True, serialize=False, verbose_name="ID")),
                ("name", models.CharField(max_length=30, unique=True)),
                ("cert_fingerprint", models.CharField(max_length=64, unique=True)),
                ("allowed_ips", models.TextField(blank=True, default="")),
                ("allowed_group_id", models.IntegerField(default=0)),
                ("enabled", models.BooleanField(default=True)),
                ("created_at", models.DateTimeField(auto_now_add=True)),
            ],
            options={"db_table": "seafgw_gateway"},
        ),
        migrations.CreateModel(
            name="TokenIssueLog",
            fields=[
                ("id", models.AutoField(auto_created=True, primary_key=True, serialize=False, verbose_name="ID")),
                ("gateway_name", models.CharField(max_length=30)),
                ("username", models.CharField(max_length=255)),
                ("ip", models.CharField(max_length=64)),
                ("granted", models.BooleanField()),
                ("reason", models.CharField(blank=True, default="", max_length=255)),
                ("created_at", models.DateTimeField(auto_now_add=True, db_index=True)),
            ],
            options={"db_table": "seafgw_token_log"},
        ),
    ]
