#!/usr/bin/env python3
"""A manifest-driven REST CRUD provider for nod (ADR-030).

The provider is agnostic about the API: settings describe the base URL, the
kind -> endpoint map and the ownership marker. It speaks JSON Lines over
stdin/stdout and imports nothing from nod.

Example settings:

    {
      "baseUrl": "http://127.0.0.1:8080",
      "tokenEnv": "API_TOKEN",
      "headers": {"X-Fleet": "prod"},
      "resources": {
        "example.item": {
          "list":   {"method": "GET",    "path": "/items"},
          "create": {"method": "POST",   "path": "/items"},
          "update": {"method": "PATCH",  "path": "/items/{id}"},
          "delete": {"method": "DELETE", "path": "/items/{id}"},
          "idField": "id",
          "listField": "data.items",
          "ownedField": "meta.owner",
          "ownedValue": "nod",
          "includeIdInBody": true
        }
      }
    }
"""

import copy
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

PROTOCOL = 2

SETTINGS_SCHEMA = {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "type": "object",
    "required": ["baseUrl", "resources"],
    "properties": {
        "baseUrl": {
            "type": "string",
            "minLength": 1,
            "description": "Base URL of the REST API",
        },
        "tokenEnv": {
            "type": "string",
            "minLength": 1,
            "description": "Environment variable holding a bearer token",
        },
        "headers": {
            "type": "object",
            "additionalProperties": {"type": "string"},
            "description": "Literal headers sent with every request",
        },
        "resources": {
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "required": ["list", "create", "update", "delete"],
                "properties": {
                    "list": {"$ref": "#/$defs/operation"},
                    "create": {"$ref": "#/$defs/operation"},
                    "update": {"$ref": "#/$defs/operation"},
                    "delete": {"$ref": "#/$defs/operation"},
                    "idField": {"type": "string", "minLength": 1, "default": "id"},
                    "listField": {"type": "string", "minLength": 1},
                    "ownedField": {"type": "string", "minLength": 1},
                    "ownedValue": {"type": "string", "default": "nod"},
                    "includeIdInBody": {"type": "boolean", "default": True},
                },
            },
        },
    },
    "$defs": {
        "operation": {
            "type": "object",
            "required": ["method", "path"],
            "properties": {
                "method": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
            },
        }
    },
}


class HttpError(Exception):
    """A classified failure mapped onto the provider protocol."""

    def __init__(self, kind, message, retry_after_secs=None):
        super().__init__(message)
        self.kind = kind
        self.message = message
        self.retry_after_secs = retry_after_secs

    def to_dict(self):
        result = {"kind": self.kind, "message": self.message}
        if self.retry_after_secs is not None:
            result["retry_after_secs"] = self.retry_after_secs
        return result


def handshake():
    return {
        "provider": "http",
        "version": "0.1.0",
        "protocol": PROTOCOL,
        "kinds": [],
        "ownership": "marker",
        "settings_schema": SETTINGS_SCHEMA,
    }


def _require_string(value, field):
    if not isinstance(value, str) or not value:
        raise HttpError("config", f"{field} must be a non-empty string")
    return value


def parse_settings(request):
    config = request.get("config")
    if config is None:
        config = {}
    if not isinstance(config, dict):
        raise HttpError("config", "config must be an object")

    base_url = _require_string(config.get("baseUrl"), "config.baseUrl")

    token_env = config.get("tokenEnv")
    if token_env is not None:
        token_env = _require_string(token_env, "config.tokenEnv")

    raw_headers = config.get("headers", {})
    if not isinstance(raw_headers, dict) or not all(
        isinstance(key, str) and isinstance(value, str)
        for key, value in raw_headers.items()
    ):
        raise HttpError("config", "config.headers must be an object of strings")

    raw_resources = config.get("resources")
    if not isinstance(raw_resources, dict):
        raise HttpError("config", "config.resources must be an object")

    resources = {}
    for kind, raw in raw_resources.items():
        if not isinstance(kind, str) or not kind:
            raise HttpError("config", "config.resources keys must be non-empty strings")
        if not isinstance(raw, dict):
            raise HttpError("config", f"config.resources.{kind} must be an object")
        operations = {}
        for name in ("list", "create", "update", "delete"):
            operation = raw.get(name)
            if not isinstance(operation, dict):
                raise HttpError(
                    "config", f"config.resources.{kind}.{name} must be an object"
                )
            method = _require_string(
                operation.get("method"),
                f"config.resources.{kind}.{name}.method",
            ).upper()
            path = _require_string(
                operation.get("path"),
                f"config.resources.{kind}.{name}.path",
            )
            operations[name] = {"method": method, "path": path}

        id_field = raw.get("idField", "id")
        if not isinstance(id_field, str) or not id_field:
            raise HttpError("config", f"config.resources.{kind}.idField must be a string")
        list_field = raw.get("listField")
        if list_field is not None and (not isinstance(list_field, str) or not list_field):
            raise HttpError("config", f"config.resources.{kind}.listField must be a string")
        owned_field = raw.get("ownedField")
        if owned_field is not None and (not isinstance(owned_field, str) or not owned_field):
            raise HttpError("config", f"config.resources.{kind}.ownedField must be a string")
        owned_value = raw.get("ownedValue", "nod")
        if not isinstance(owned_value, str):
            raise HttpError("config", f"config.resources.{kind}.ownedValue must be a string")
        include_id = raw.get("includeIdInBody", True)
        if not isinstance(include_id, bool):
            raise HttpError(
                "config", f"config.resources.{kind}.includeIdInBody must be a boolean"
            )

        resources[kind] = {
            **operations,
            "id_field": id_field,
            "list_field": list_field,
            "owned_field": owned_field,
            "owned_value": owned_value,
            "include_id_in_body": include_id,
        }

    return {
        "base_url": base_url,
        "token_env": token_env,
        "headers": dict(raw_headers),
        "resources": resources,
    }


def get_path(obj, path):
    current = obj
    for part in path.split("."):
        if not isinstance(current, dict) or part not in current:
            return None
        current = current[part]
    return current


def set_path(obj, path, value):
    parts = path.split(".")
    current = obj
    for part in parts[:-1]:
        child = current.get(part)
        if not isinstance(child, dict):
            child = {}
            current[part] = child
        current = child
    current[parts[-1]] = value


def remove_path(obj, path):
    parts = path.split(".")
    stack = []
    current = obj
    for part in parts:
        if not isinstance(current, dict) or part not in current:
            return
        stack.append((current, part))
        current = current[part]
    parent, key = stack[-1]
    parent.pop(key, None)
    for parent, key in reversed(stack[:-1]):
        child = parent.get(key)
        if isinstance(child, dict) and not child:
            parent.pop(key, None)
        else:
            break


def join_url(base_url, path):
    if path.startswith("http://") or path.startswith("https://"):
        return path
    return base_url.rstrip("/") + "/" + path.lstrip("/")


def expand_path(path, resource_id):
    if resource_id is None:
        return path
    encoded = urllib.parse.quote(str(resource_id), safe="")
    return path.replace("{id}", encoded)


def build_headers(settings, has_body):
    headers = dict(settings["headers"])
    headers.setdefault("Accept", "application/json")
    token_env = settings["token_env"]
    if token_env:
        token = os.environ.get(token_env)
        if not token:
            raise HttpError("config", f"environment variable {token_env} is not set")
        headers["Authorization"] = f"Bearer {token}"
    if has_body:
        headers.setdefault("Content-Type", "application/json")
    return headers


def parse_retry_after(value):
    if value is None:
        return None
    value = value.strip()
    if value.isdigit():
        return int(value)
    return None


def response_message(raw):
    if not raw:
        return None
    try:
        value = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        text = raw.decode("utf-8", "replace").strip()
        return text[:200] or None
    if isinstance(value, dict):
        for key in ("message", "detail"):
            candidate = value.get(key)
            if isinstance(candidate, str) and candidate:
                return candidate
        error = value.get("error")
        if isinstance(error, str) and error:
            return error
        if isinstance(error, dict):
            candidate = error.get("message")
            if isinstance(candidate, str) and candidate:
                return candidate
    return None


def request_json(settings, method, path, body=None, resource_id=None):
    url = join_url(settings["base_url"], expand_path(path, resource_id))
    headers = build_headers(settings, body is not None)
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
    request = urllib.request.Request(
        url, data=data, headers=headers, method=method.upper()
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            raw = response.read()
    except urllib.error.HTTPError as error:
        raw = error.read()
        retry_after = parse_retry_after(error.headers.get("Retry-After"))
        detail = response_message(raw) or f"HTTP {error.code}"
        if error.code in (401, 403):
            raise HttpError("auth", detail)
        if error.code == 429:
            raise HttpError("rate-limited", detail, retry_after)
        if 500 <= error.code <= 599:
            raise HttpError("transient", detail)
        raise HttpError("config", detail)
    except urllib.error.URLError as error:
        raise HttpError("transient", f"request failed: {error.reason}")
    except OSError as error:
        raise HttpError("transient", f"request failed: {error}")
    if not raw:
        return None
    try:
        return json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise HttpError("transient", f"invalid JSON response: {error}")


def extract_list(payload, list_field):
    if list_field:
        value = get_path(payload, list_field)
        if not isinstance(value, list):
            raise HttpError(
                "protocol", f"list response has no array at `{list_field}`"
            )
        return value
    if payload is None:
        return []
    if not isinstance(payload, list):
        raise HttpError("protocol", "list response is not an array")
    return payload


def resource_from_item(kind, config, item):
    if not isinstance(item, dict):
        raise HttpError("protocol", f"kind `{kind}`: list item is not an object")
    raw_id = get_path(item, config["id_field"])
    if raw_id is None or isinstance(raw_id, (dict, list)):
        raise HttpError(
            "protocol",
            f"kind `{kind}`: item is missing id field `{config['id_field']}`",
        )
    resource_id = str(raw_id)
    attributes = copy.deepcopy(item)
    remove_path(attributes, config["id_field"])
    owned = False
    if config["owned_field"]:
        remove_path(attributes, config["owned_field"])
        owned = get_path(item, config["owned_field"]) == config["owned_value"]
    return {
        "kind": kind,
        "id": resource_id,
        "attributes": attributes,
        "owned": owned,
    }


def observe(request):
    settings = parse_settings(request)
    resources = []
    for kind in sorted(settings["resources"]):
        config = settings["resources"][kind]
        list_op = config["list"]
        payload = request_json(settings, list_op["method"], list_op["path"])
        items = extract_list(payload, config["list_field"])
        for item in items:
            resources.append(resource_from_item(kind, config, item))
    return {"resources": resources, "conditions": []}


def fetch_current(settings, kind, resource_id):
    config = settings["resources"][kind]
    list_op = config["list"]
    payload = request_json(settings, list_op["method"], list_op["path"])
    items = extract_list(payload, config["list_field"])
    for item in items:
        resource = resource_from_item(kind, config, item)
        if resource["id"] == resource_id:
            return resource
    return None


def parse_resources(value, field):
    if value is None:
        return []
    if not isinstance(value, list):
        raise HttpError("protocol", f"{field} must be an array")
    resources = []
    for item in value:
        if not isinstance(item, dict):
            raise HttpError("protocol", f"{field} entries must be objects")
        kind = item.get("kind")
        resource_id = item.get("id")
        if not isinstance(kind, str) or not kind or not isinstance(resource_id, str):
            raise HttpError("protocol", f"{field} entries need string kind and id")
        resources.append(item)
    return resources


def plan(request):
    settings = parse_settings(request)
    desired = parse_resources(request.get("desired"), "desired")
    observed = parse_resources(request.get("observed"), "observed")
    changes = []

    observed_by_key = {(item["kind"], item["id"]): item for item in observed}
    desired_keys = set()
    for want in desired:
        kind = want["kind"]
        if kind not in settings["resources"]:
            raise HttpError("config", f"kind `{kind}` is not configured in settings.resources")
        key = (kind, want["id"])
        desired_keys.add(key)
        current = observed_by_key.get(key)
        want_attributes = want.get("attributes", {})
        if not isinstance(want_attributes, dict):
            want_attributes = {}
        if current is None:
            changes.append(
                {
                    "kind": "create",
                    "owned": True,
                    "destructive": False,
                    "resource": want,
                }
            )
            continue
        current_attributes = current.get("attributes", {})
        if not isinstance(current_attributes, dict):
            current_attributes = {}
        if current_attributes != want_attributes:
            changes.append(
                {
                    "kind": "update",
                    "owned": bool(current.get("owned", False)),
                    "destructive": False,
                    "resource": want,
                }
            )

    for current in observed:
        key = (current["kind"], current["id"])
        if key in desired_keys:
            continue
        changes.append(
            {
                "kind": "delete",
                "owned": bool(current.get("owned", False)),
                "destructive": True,
                "resource": {
                    "kind": current["kind"],
                    "id": current["id"],
                    "attributes": current.get("attributes", {}),
                },
            }
        )
    return {"changes": changes, "conditions": []}


def failed_entry(resource_kind, resource_id, error):
    return {
        "kind": resource_kind,
        "id": resource_id,
        "ok": False,
        "message": error.message,
        "error": error.to_dict(),
    }


def apply(request):
    settings = parse_settings(request)
    raw_changes = request.get("changes", [])
    if not isinstance(raw_changes, list):
        raise HttpError("protocol", "changes must be an array")

    applied = []
    conditions = []
    for change in raw_changes:
        if not isinstance(change, dict):
            raise HttpError("protocol", "changes entries must be objects")
        kind = change.get("kind")
        resource = change.get("resource")
        if kind not in ("create", "update", "delete") or not isinstance(resource, dict):
            raise HttpError("protocol", "changes entries need kind and resource")
        resource_kind = resource.get("kind")
        resource_id = resource.get("id")
        if not isinstance(resource_kind, str) or not isinstance(resource_id, str):
            raise HttpError("protocol", "resource needs string kind and id")

        if not change.get("owned", False):
            applied.append(
                failed_entry(
                    resource_kind,
                    resource_id,
                    HttpError("config", "refusing to change an unowned resource"),
                )
            )
            continue

        config = settings["resources"].get(resource_kind)
        if config is None:
            applied.append(
                failed_entry(
                    resource_kind,
                    resource_id,
                    HttpError(
                        "config",
                        f"kind `{resource_kind}` is not configured in settings.resources",
                    ),
                )
            )
            continue

        try:
            if kind in ("update", "delete"):
                # Refetch the current resource before every mutation. A change
                # since the core's observation is a per-change conflict and the
                # provider writes nothing for it.
                expected = change.get("expected")
                if not isinstance(expected, dict):
                    raise HttpError(
                        "conflict", "missing expected state for mutation"
                    )
                if (
                    expected.get("kind") != resource_kind
                    or expected.get("id") != resource_id
                ):
                    raise HttpError(
                        "conflict", "expected state names another resource"
                    )
                current = fetch_current(settings, resource_kind, resource_id)
                if current is None:
                    raise HttpError(
                        "conflict", "resource vanished since observation"
                    )
                if current.get("attributes", {}) != expected.get("attributes", {}):
                    raise HttpError(
                        "conflict", "resource changed since observation"
                    )
            if kind == "delete":
                operation = config["delete"]
                request_json(
                    settings,
                    operation["method"],
                    operation["path"],
                    None,
                    resource_id,
                )
            else:
                operation = config[kind]
                attributes = resource.get("attributes", {})
                if attributes is None:
                    attributes = {}
                if not isinstance(attributes, dict):
                    raise HttpError(
                        "config",
                        f"resource `{resource_id}` attributes must be an object",
                    )
                body = copy.deepcopy(attributes)
                if config["include_id_in_body"]:
                    set_path(body, config["id_field"], resource_id)
                if config["owned_field"]:
                    set_path(body, config["owned_field"], config["owned_value"])
                request_json(
                    settings,
                    operation["method"],
                    operation["path"],
                    body,
                    resource_id,
                )
            applied.append(
                {"kind": resource_kind, "id": resource_id, "ok": True, "message": ""}
            )
        except HttpError as error:
            applied.append(failed_entry(resource_kind, resource_id, error))
            if error.kind in ("auth", "rate-limited"):
                if not any(
                    condition["kind"] == error.kind
                    and condition["message"] == error.message
                    for condition in conditions
                ):
                    conditions.append(
                        {"kind": error.kind, "message": error.message}
                    )
    return {"applied": applied, "conditions": conditions}


def handle(request):
    operation = request.get("op")
    if operation is None:
        return handshake()
    try:
        if operation == "observe":
            return observe(request)
        if operation == "plan":
            return plan(request)
        if operation == "apply":
            return apply(request)
        return {
            "error": {"kind": "protocol", "message": f"unknown operation {operation}"}
        }
    except HttpError as error:
        return {"error": error.to_dict()}


def main():
    for line in sys.stdin:
        if not line.strip():
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError as error:
            response = {
                "error": {"kind": "protocol", "message": f"invalid json: {error}"}
            }
        else:
            try:
                response = handle(request)
            except ValueError as error:
                response = {"error": {"kind": "config", "message": str(error)}}
        stdout_line = json.dumps(response)
        sys.stdout.write(stdout_line + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
