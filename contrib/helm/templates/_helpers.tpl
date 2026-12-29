{{/*
Expand the name of the chart.
*/}}
{{- define "lore.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
We truncate at 63 chars because some Kubernetes name fields are limited to this (by the DNS naming spec).
If release name contains chart name it will be used as a full name.
*/}}
{{- define "lore.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
The container image reference, from either the map form (repository + tag/digest)
or the legacy bare string. digest wins over tag; an empty tag falls back to
Chart.appVersion, so chart and image cannot drift apart by omission.

Every template that names the image must go through this, or the two forms
disagree depending on which one you read.
*/}}
{{- define "lore.image" -}}
{{- if kindIs "map" .Values.image -}}
{{- $repo := .Values.image.repository | required "image.repository is required when image is a map" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" $repo .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" $repo (.Values.image.tag | default .Chart.AppVersion | toString) -}}
{{- end -}}
{{- else -}}
{{- .Values.image | required "image is required: set image.repository (and optionally image.tag or image.digest)" -}}
{{- end -}}
{{- end -}}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "lore.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "lore.labels" -}}
helm.sh/chart: {{ include "lore.chart" . }}
{{ include "lore.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "lore.selectorLabels" -}}
app.kubernetes.io/name: {{ include "lore.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Handler StatefulSet fully qualified name (the A/B caching tier).
*/}}
{{- define "lore.handlerFullname" -}}
{{- printf "%s-handler" (include "lore.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Data selector labels: base selector labels plus the data component.
Used by the data StatefulSet (Pod C) and the public/headless Services in tiered mode.
*/}}
{{- define "lore.dataSelectorLabels" -}}
{{ include "lore.selectorLabels" . }}
app.kubernetes.io/component: data
{{- end }}

{{/*
Handler selector labels: base selector labels plus the handler component.
Used by the handler StatefulSet (Pods A/B), its headless Service, and the handler PDB.
*/}}
{{- define "lore.handlerSelectorLabels" -}}
{{ include "lore.selectorLabels" . }}
app.kubernetes.io/component: handler
{{- end }}

{{/*
Effective storage type for a tier's persistence dict.
Honors the legacy `enabled: false` (data tier) as emptyDir; otherwise `type`
(default pvc). Call with the persistence dict, e.g. (include "lore.storageType" .Values.data.persistence).
*/}}
{{- define "lore.storageType" -}}
{{- if and (hasKey . "enabled") (not .enabled) -}}
emptyDir
{{- else -}}
{{- .type | default "pvc" -}}
{{- end -}}
{{- end -}}

{{/*
Pod-spec volume for the /data mount when the tier is NOT pvc-backed.
Renders nothing for pvc (a volumeClaimTemplate supplies the volume instead).
Call with (dict "p" <persistence> "name" "data|cache").
*/}}
{{- define "lore.storagePodVolume" -}}
{{- $p := .p -}}
{{- $t := include "lore.storageType" $p -}}
{{- if eq $t "hostPath" }}
- name: {{ .name }}
  hostPath:
    path: {{ (($p.hostPath).path) | required (printf "%s.persistence.hostPath.path is required when type=hostPath" (ternary "handler" "data" (eq .name "cache"))) }}
    type: {{ ($p.hostPath).type | default "DirectoryOrCreate" }}
{{- else if eq $t "emptyDir" }}
{{- $ed := $p.emptyDir | default dict }}
- name: {{ .name }}
  emptyDir:
    {{- if $ed.medium }}
    medium: {{ $ed.medium }}
    {{- end }}
    {{- if $ed.sizeLimit }}
    sizeLimit: {{ $ed.sizeLimit }}
    {{- end }}
    {{- if and (not $ed.medium) (not $ed.sizeLimit) }} {}
    {{- end }}
{{- end }}
{{- end -}}

{{/*
volumeClaimTemplates block for the /data mount when the tier IS pvc-backed.
Renders nothing for hostPath/emptyDir. Call with (dict "p" <persistence> "name" "data|cache").
*/}}
{{- define "lore.storageClaimTemplate" -}}
{{- $p := .p -}}
{{- if eq (include "lore.storageType" $p) "pvc" }}
volumeClaimTemplates:
  - metadata:
      name: {{ .name }}
    spec:
      accessModes:
        - {{ $p.accessMode | default "ReadWriteOnce" }}
      resources:
        requests:
          storage: {{ $p.size | default "10Gi" }}
      {{- if $p.storageClass }}
      storageClassName: {{ $p.storageClass }}
      {{- end }}
{{- end }}
{{- end -}}

{{/*
Init container that fixes ownership of a hostPath /data mount. The kubelet creates
a hostPath (DirectoryOrCreate) dir as root:root, but the server runs as non-root and
fsGroup does not apply to hostPath — so without this the non-root process cannot
write its store. Renders only when the tier's type is hostPath.
Call with (dict "ctx" . "p" <persistence> "name" "data|cache").
*/}}
{{- define "lore.hostPathInit" -}}
{{- $ctx := .ctx -}}
{{- if eq (include "lore.storageType" .p) "hostPath" }}
  - name: init-hostpath-perms
    image: {{ include "lore.image" $ctx | quote }}
    imagePullPolicy: {{ $ctx.Values.imagePullPolicy }}
    # Create this pod's own subdirectory under the shared host path and fix its
    # ownership. StatefulSet replicas can share a node, and a hostPath is the same
    # directory for every pod on that node — so each pod gets its own subdir
    # (matched by subPathExpr $(POD_NAME) on the main container) to avoid two
    # servers colliding on one local store.
    command:
      - sh
      - -c
      - 'mkdir -p "/data/${POD_NAME}" && chown {{ $ctx.Values.podSecurityContext.runAsUser }}:{{ $ctx.Values.podSecurityContext.fsGroup }} "/data/${POD_NAME}"'
    env:
      - name: POD_NAME
        valueFrom:
          fieldRef:
            fieldPath: metadata.name
    securityContext:
      runAsUser: 0
      runAsNonRoot: false
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        # runs as root only to prepare the pod's subdir; DAC_OVERRIDE/FOWNER let it
        # mkdir + chown regardless of the shared host dir's existing ownership.
        drop: ["ALL"]
        add: ["CHOWN", "DAC_OVERRIDE", "FOWNER"]
    volumeMounts:
      - name: {{ .name }}
        mountPath: /data
{{- end }}
{{- end -}}

{{/*
True when gRPC really is served over TLS: tls.grpcTls is on and the mode gives the
chart a cert to point at. Ephemeral does not, so configmap.yaml rejects it.

This is the one place that answers "does lores:// work". Use it instead of writing
the same check again, or the callers drift apart.
*/}}
{{- define "lore.grpcTlsActive" -}}
{{- if and .Values.tls.grpcTls (ne .Values.tls.mode "ephemeral") -}}true{{- end -}}
{{- end -}}

{{/*
True when the pods need the chart-managed certificate added to their own trust
store: tls.grpcTls makes the data pod's gRPC listener TLS-only, so a handler dials
it over lores:// and must verify that cert. A chart-managed cert is not in the
image's CA bundle, so without this the handler fails with
InvalidCertificate(UnknownIssuer) and every read through a handler returns "Not found".
*/}}
{{- define "lore.needsCaBundle" -}}
{{- include "lore.grpcTlsActive" . -}}
{{- end -}}

{{/*
Init container that builds a CA bundle of the image's public roots PLUS the
chart-managed cert, into the ca-bundle emptyDir. SSL_CERT_FILE then points at it.
Concatenating (rather than pointing SSL_CERT_FILE straight at the chart cert) keeps
public roots working for OTLP/JWKS endpoints. Call with the root context.
*/}}
{{- define "lore.caBundleInit" -}}
{{- if include "lore.needsCaBundle" . }}
  - name: init-ca-bundle
    image: {{ include "lore.image" . | quote }}
    imagePullPolicy: {{ .Values.imagePullPolicy }}
    command:
      - sh
      - -c
      - 'cat /etc/ssl/certs/ca-certificates.crt "/etc/lore/certs/{{ .Values.tls.certKey }}" > /etc/lore/ca/bundle.crt'
    securityContext:
      {{- toYaml .Values.securityContext | nindent 6 }}
    volumeMounts:
      - name: certs
        mountPath: /etc/lore/certs
        readOnly: true
      - name: ca-bundle
        mountPath: /etc/lore/ca
{{- end }}
{{- end -}}

{{/*
The pod's initContainers key, emitted once with whichever init containers apply.
Two separate helpers each emitting `initContainers:` would produce a duplicate YAML
key and silently drop one. Call with (dict "ctx" . "p" <persistence> "name" "data|cache").
*/}}
{{- define "lore.initContainers" -}}
{{- $hostPath := include "lore.hostPathInit" . -}}
{{- $caBundle := include "lore.caBundleInit" .ctx -}}
{{- $identity := include "lore.identityInit" . -}}
{{- if or (trim $hostPath) (trim $caBundle) (trim $identity) }}
initContainers:
{{- $caBundle }}
{{- $hostPath }}
{{- $identity }}
{{- end }}
{{- end -}}

{{/*
The Secret seeding a tier's token store at /data/auth, the login its remote stores
present upstream: backend.edge.identity for an edge's data pods, handler.identity for
the handlers. Empty when the tier has none. Call with (dict "ctx" . "name" "data|cache").
*/}}
{{- define "lore.identitySecret" -}}
{{- if eq .name "cache" -}}
{{- .ctx.Values.handler.identity.secretName -}}
{{- else if eq .ctx.Values.backend.type "edge" -}}
{{- .ctx.Values.backend.edge.identity.secretName -}}
{{- end -}}
{{- end -}}

{{/*
The token store directory of a tier: /data/auth when lore.identitySecret seeds it,
else the /tmp emptyDir. Call with (dict "ctx" . "name" "data|cache").
*/}}
{{- define "lore.authPath" -}}
{{- ternary "/data/auth" "/tmp/lore-auth" (ne (include "lore.identitySecret" .) "") -}}
{{- end -}}

{{/*
The pod volume of a tier's identity Secret, read by lore.identityInit. Renders nothing
without one. Call with (dict "ctx" . "name" "data|cache").
*/}}
{{- define "lore.identityVolume" -}}
{{- with include "lore.identitySecret" . -}}
- name: identity
  secret:
    secretName: {{ . }}
    defaultMode: 0440  # readable by the pod user through fsGroup
{{- end -}}
{{- end -}}

{{/*
Init container that copies the tier's identity Secret to /data/auth unless a token
store is already there: the server renews the login in place, so the copy on the
volume is the newer one. Runs after lore.hostPathInit.
Call with (dict "ctx" . "p" <persistence> "name" "data|cache").
*/}}
{{- define "lore.identityInit" -}}
{{- $ctx := .ctx -}}
{{- if include "lore.identitySecret" . }}
  - name: init-identity
    image: {{ include "lore.image" $ctx | quote }}
    imagePullPolicy: {{ $ctx.Values.imagePullPolicy }}
    command:
      - sh
      - -c
      - 'if [ -e /data/auth/tokenstore.toml ]; then echo "keeping the token store on the volume"; else mkdir -p /data/auth && chmod 700 /data/auth && cp /etc/lore/identity/* /data/auth/ && chmod 600 /data/auth/* && echo "seeded the token store from the identity Secret"; fi'
    securityContext:
      {{- toYaml $ctx.Values.securityContext | nindent 6 }}
    volumeMounts:
      - name: identity
        mountPath: /etc/lore/identity
        readOnly: true
      - name: {{ .name }}
        mountPath: /data
        {{- if eq (include "lore.storageType" .p) "hostPath" }}
        subPathExpr: $(POD_NAME)
        {{- end }}
    {{- if eq (include "lore.storageType" .p) "hostPath" }}
    env:
      - name: POD_NAME
        valueFrom:
          fieldRef:
            fieldPath: metadata.name
    {{- end }}
{{- end }}
{{- end -}}

{{/*
Create the name of the service account to use
*/}}
{{- define "lore.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "lore.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
TLS secret name.
Returns existingSecret when mode=secret, otherwise returns <fullname>-tls.
*/}}
{{- define "lore.tlsSecretName" -}}
{{- if and (eq .Values.tls.mode "secret") .Values.tls.existingSecret }}
{{- .Values.tls.existingSecret }}
{{- else }}
{{- printf "%s-tls" (include "lore.fullname" .) }}
{{- end }}
{{- end }}

{{/*
Convert a Kubernetes quantity ("200Gi", "500M", "1024") to a byte count. The
server's TOML wants bytes, but every other size in this chart is a k8s quantity,
and max_size only makes sense read against the volume it must stay inside.

Fractions are rejected, not rounded: atoi would truncate "1.5Gi" to 1 byte.
*/}}
{{- define "lore.toBytes" -}}
{{- $q := . | toString | trim -}}
{{- $suffix := regexFind "[KMGTP]i?$" $q -}}
{{- $digits := trimSuffix $suffix $q -}}
{{- if not (regexMatch "^[0-9]+$" $digits) -}}
{{- fail (printf "cannot read %q as a size: use a whole number of bytes with an optional Ki/Mi/Gi/Ti suffix (write 1536Mi rather than 1.5Gi)" $q) -}}
{{- end -}}
{{- $factors := dict "" 1 "K" 1000 "M" 1000000 "G" 1000000000 "T" 1000000000000 "P" 1000000000000000 "Ki" 1024 "Mi" 1048576 "Gi" 1073741824 "Ti" 1099511627776 "Pi" 1125899906842624 -}}
{{- mul (atoi $digits) (index $factors $suffix) -}}
{{- end -}}

{{/*
Garbage-collection keys for a local immutable store, as bare TOML keys. Call with
a store map (.Values.data.store or .Values.handler.store).

These MUST render directly under the [immutable_store...] header they configure
and before any other table opens — see the TOML ORDERING INVARIANT on
lore.serverHttpToml.

Emitting nothing is meaningful: the server reads an absent cap as 0, and 0
disables that background task outright (lore-storage maintenance.rs `spawn_gc`),
so a store with neither cap set grows without bound.
*/}}
{{- define "lore.storeGcToml" -}}
{{- $lines := list -}}
{{- with .maxSize }}{{ $lines = append $lines (printf "max_size = %s" (include "lore.toBytes" .)) }}{{ end -}}
{{- with .maxCapacity }}{{ $lines = append $lines (printf "max_capacity = %d" (int64 .)) }}{{ end -}}
{{- with .compactionDelaySeconds }}{{ $lines = append $lines (printf "compaction_delay = %d" (int64 (mul . 1000))) }}{{ end -}}
{{- with .evictionDelaySeconds }}{{ $lines = append $lines (printf "eviction_delay = %d" (int64 (mul . 1000))) }}{{ end -}}
{{- join "\n" $lines -}}
{{- end -}}

{{/*
The complete [server.http] table: its header plus EVERY bare (non-table) key that
belongs to it, emitted as one unit.

TOML ORDERING INVARIANT — a bare `key = value` line belongs to whichever table
header last preceded it. So every block that opens a table of its own
(lore.replicationToml, lore.telemetryToml, config.extra) must be rendered AFTER
this include, and no bare [server.http] key may be written outside of it.
Otherwise the key silently lands in an unrelated table and is ignored.

Call with (dict "ctx" $ "storeHealthCheck" true|false).
*/}}
{{- define "lore.serverHttpToml" -}}
{{- $ctx := .ctx -}}
[server.http]
store_health_check = {{ .storeHealthCheck }}
{{- if $ctx.Values.presignedUrl.enabled }}
presigned_url_min_ttl_seconds = {{ $ctx.Values.presignedUrl.minTtlSeconds }}
presigned_url_default_ttl_seconds = {{ $ctx.Values.presignedUrl.defaultTtlSeconds }}
presigned_url_max_ttl_seconds = {{ $ctx.Values.presignedUrl.maxTtlSeconds }}
{{- end }}
{{- end -}}

{{/*
The auth tables of the server config, from .Values.auth: [environment.endpoint] when
authUrl is set, [server.auth], [server.auth.jwk] when jwksEndpoint is set, and
[server.auth.oidc] when oidc.clientId is set. Callers gate this on
.Values.auth.enabled. Root context.
*/}}
{{- define "lore.authToml" -}}
{{- $auth := .Values.auth -}}
{{- $oidc := $auth.oidc | default dict -}}
{{- with $auth.authUrl -}}
[environment.endpoint]
auth_url = {{ . | quote }}

{{ end -}}
[server.auth]
jwt_issuer = {{ $auth.issuer | quote }}
jwt_audience = {{ include "lore.tomlStrings" $auth.audience }}
{{- with $auth.permissionClaim }}
permission_claim = {{ . | quote }}
{{- end }}
{{- with $auth.resourceClaim }}
resource_claim = {{ . | quote }}
{{- end }}
{{- with $auth.jwksEndpoint }}

[server.auth.jwk]
endpoint = {{ . | quote }}
{{- end }}
{{- if $oidc.clientId }}

[server.auth.oidc]
client_id = {{ $oidc.clientId | quote }}
{{- with $oidc.scopes }}
scopes = {{ include "lore.tomlStrings" . }}
{{- end }}
{{- with $oidc.clientCredentialsScopes }}
client_credentials_scopes = {{ include "lore.tomlStrings" . }}
{{- end }}
{{- if $oidc.preferred }}
preferred = true
{{- end }}
{{- with $oidc.resourceTemplate }}
resource_template = {{ . | quote }}
{{- end }}
{{- with $oidc.scopeTemplate }}
scope_template = {{ . | quote }}
{{- end }}
{{- with $oidc.tokenExchangeIssuer }}
token_exchange_issuer = {{ . | quote }}
{{- end }}
{{- end }}
{{- end -}}

{{/*
A list of strings as a TOML array.
*/}}
{{- define "lore.tomlStrings" -}}
[{{ range $idx, $value := . }}{{ if $idx }}, {{ end }}{{ $value | quote }}{{ end }}]
{{- end -}}

{{/*
Telemetry (OTLP) TOML block for the server config. Lore exports logs/metrics/traces
over OTLP/gRPC — there is no Prometheus scrape endpoint — so this configures an OTLP
exporter. Callers gate this on .Values.telemetry.exporter.endpoint (setting the
endpoint is what actually enables export). Call with the root context.
*/}}
{{- define "lore.telemetryToml" -}}
{{- $t := .Values.telemetry -}}
[telemetry.exporter]
endpoint = {{ $t.exporter.endpoint | quote }}
queue_size = {{ $t.exporter.queueSize }}
timeout = {{ $t.exporter.timeoutMs }}

[telemetry.logger]
enable_otlp = {{ $t.logger.enableOtlp }}
format = {{ $t.logger.format | quote }}
output = {{ $t.logger.output | quote }}

[telemetry.metrics]
export_interval_millis = {{ $t.metrics.exportIntervalMillis }}
sample_interval_millis = {{ $t.metrics.sampleIntervalMillis }}

[telemetry.traces]
sample_rate = {{ $t.traces.sampleRate }}
sample_rate_low_tier = {{ $t.traces.sampleRateLowTier }}
{{- with $t.traces.serviceName }}
service_name = {{ . | quote }}
{{- end }}
{{- with $t.additionalLabels }}

[telemetry.additional_labels]
{{- range $k, $v := . }}
{{ $k }} = {{ $v | quote }}
{{- end }}
{{- end }}
{{- end -}}

{{/*
Internal replication TOML: the quic_internal (UDP) + grpc_internal (TCP) endpoints
on port 41340 for server-to-server (cross-cluster) replication, plus topology peers.
Both endpoints require mutual TLS. Callers gate this on .Values.replication.enabled.
Only rendered for the DATA tier (handlers are caches and do not replicate). Root ctx.

TABLE NAMES ARE VERSION-DEPENDENT. loreserver v0.8.4 renamed the gRPC half of this
endpoint from [server.replication] to [server.grpc_internal] (default.toml:61). The
QUIC half, [server.quic_internal], is unchanged.

  <= v0.8.3   [server.replication]
  >= v0.8.4   [server.grpc_internal]   <- what this chart emits

The chart targets v0.8.4+ only. This matters because #[serde(deny_unknown_fields)]
is off in the server: on an older server the table name is silently discarded, so
replication never starts, with no error in the log.
Verified by diffing the v0.8.3 and v0.8.6 release tarballs: v0.8.6's binary contains
"grpc_internal" and the warning "[server.grpc_internal] starting WITHOUT mTLS ...",
and no [server.replication] table remains in any of its config files.
*/}}
{{- define "lore.replicationToml" -}}
{{- $r := .Values.replication -}}
[server.quic_internal]
enabled = true
host = "0.0.0.0"
port = {{ $r.port }}
verify_client_certs = {{ $r.verifyClientCerts }}
{{- if $r.tls.secretName }}

[server.quic_internal.certificate]
cert_file = "/etc/lore/replication-tls/{{ $r.tls.certKey }}"
pkey_file = "/etc/lore/replication-tls/{{ $r.tls.keyKey }}"
cert_chain = "/etc/lore/replication-tls/{{ $r.tls.caKey }}"
{{- end }}

[server.grpc_internal]
enabled = true
host = "0.0.0.0"
port = {{ $r.port }}
verify_client_certs = {{ $r.verifyClientCerts }}
{{- if $r.tls.secretName }}

[server.grpc_internal.certificate]
cert_file = "/etc/lore/replication-tls/{{ $r.tls.certKey }}"
pkey_file = "/etc/lore/replication-tls/{{ $r.tls.keyKey }}"
cert_chain = "/etc/lore/replication-tls/{{ $r.tls.caKey }}"
{{- end }}
{{- if ne $r.topology.provider "none" }}

[topology]
{{- /* statefulset is a chart-side provider: the server sees a fixed list. */}}
provider = {{ ternary "fixed" $r.topology.provider (eq $r.topology.provider "statefulset") | quote }}
{{- if has $r.topology.provider (list "fixed" "statefulset") }}

[topology.fixed]
peers = {{ include "lore.fixedPeersToml" . }}
{{- else if eq $r.topology.provider "consul" }}
{{- with $r.topology.consul }}

[plugins.consul]
{{- range $k, $v := . }}
{{ $k }} = {{ $v | quote }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- end -}}

{{/*
Render-time checks for combinations the server refuses or would run wrongly.
Included from configmap.yaml, which every install renders. Root context.
*/}}
{{- define "lore.validate" -}}
{{- $backend := .Values.backend.type | default "local" -}}
{{- if not (has $backend (list "local" "aws" "edge")) -}}
{{- fail (printf "backend.type must be local, aws or edge, got %q" $backend) -}}
{{- end -}}
{{- $replicas := int .Values.data.replicas -}}
{{- if lt $replicas 1 -}}
{{- fail (printf "data.replicas must be at least 1, got %d" $replicas) -}}
{{- end -}}
{{- if and (gt $replicas 1) (eq $backend "local") -}}
{{- fail (printf "data.replicas=%d needs backend.type=aws or edge. With the local backend every data pod would keep its own copy of the store on its own volume, and the copies would diverge as clients write to different pods." $replicas) -}}
{{- end -}}
{{- if eq $backend "aws" -}}
{{- if ne .Values.topology.mode "single" -}}
{{- fail "backend.type=aws needs topology.mode=single. The tiered topology is a primary/cache split for the local backend; with the AWS backend the store is already shared, so every data pod serves directly." -}}
{{- end -}}
{{- range $key := list "s3Bucket" "fragmentsTable" "fragmentStateTable" "mutableTable" "locksTable" -}}
{{- if not (index $.Values.backend.aws $key) -}}
{{- fail (printf "backend.aws.%s is required when backend.type=aws" $key) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if eq $backend "edge" -}}
{{- if ne .Values.topology.mode "single" -}}
{{- fail "backend.type=edge needs topology.mode=single. An edge's store is its upstream, so every data pod serves directly; the tiered topology's data pod would go unused." -}}
{{- end -}}
{{- range $key := list "upstreamInternalAddress" "upstreamURL" -}}
{{- if not (index $.Values.backend.edge $key) -}}
{{- fail (printf "backend.edge.%s is required when backend.type=edge" $key) -}}
{{- end -}}
{{- end -}}
{{- if regexFind "://" .Values.backend.edge.upstreamInternalAddress -}}
{{- fail (printf "backend.edge.upstreamInternalAddress is host:port, without a scheme, got %q: the chart adds quics:// for content and https:// for forwarded requests." .Values.backend.edge.upstreamInternalAddress) -}}
{{- end -}}
{{- if not .Values.replication.tls.secretName -}}
{{- fail "backend.type=edge needs replication.tls.secretName: the edge reaches its upstream's replication endpoint with mutual TLS, presenting that Secret's cert." -}}
{{- end -}}
{{- end -}}
{{- if not (has .Values.data.podManagementPolicy (list "OrderedReady" "Parallel")) -}}
{{- fail (printf "data.podManagementPolicy must be OrderedReady or Parallel, got %q" .Values.data.podManagementPolicy) -}}
{{- end -}}
{{- if eq .Values.replication.topology.provider "statefulset" -}}
{{- if not .Values.replication.enabled -}}
{{- fail "replication.topology.provider=statefulset needs replication.enabled=true: peers replicate to each other on the replication port." -}}
{{- end -}}
{{- if eq $backend "local" -}}
{{- fail "replication.topology.provider=statefulset needs backend.type=aws or edge. Only their composite store replicates to peers." -}}
{{- end -}}
{{- end -}}
{{- if and .Values.replication.enabled .Values.replication.verifyClientCerts (not .Values.replication.tls.secretName) -}}
{{- fail "replication.enabled=true with replication.verifyClientCerts=true needs replication.tls.secretName: the server refuses to start its replication endpoints without a certificate, key and CA chain for mutual TLS. Set replication.verifyClientCerts=false only on an isolated network, to accept unauthenticated replication." -}}
{{- end -}}
{{- if .Values.auth.enabled -}}
{{- if not .Values.auth.issuer -}}
{{- fail "auth.enabled=true needs auth.issuer: the server refuses [server.auth] without jwt_issuer, since it would accept tokens from any issuer." -}}
{{- end -}}
{{- if not .Values.auth.audience -}}
{{- fail "auth.enabled=true needs auth.audience: the server refuses [server.auth] without jwt_audience, since it would accept tokens minted for any service." -}}
{{- end -}}
{{- if not (or .Values.auth.authUrl (.Values.auth.oidc).clientId) -}}
{{- fail "auth.enabled=true needs auth.authUrl or auth.oidc.clientId: without an authentication service the server requires [server.auth.oidc], since clients have no other way to log in." -}}
{{- end -}}
{{- include "lore.validateAuthTier" .Values.auth -}}
{{- if and (eq .Values.topology.mode "tiered") (not .Values.handler.upstreamURL) (not .Values.handler.identity.secretName) -}}
{{- fail "topology.mode=tiered with auth.enabled=true needs handler.identity.secretName: the handlers reach the data pod as clients, and it refuses them without a login." -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Render-time checks of the auth tier: Tier 2 is auth.resourceClaim with a template,
auth.authUrl takes no resourceClaim, and a template needs one of the two. With
oidc.clientId set, which writes [server.auth.oidc], at most one template is set and it
contains {id}, and oidc.tokenExchangeIssuer needs a template and is an issuer URL.
auth.issuer is an issuer URL when oidc.clientId is set or auth.jwksEndpoint is empty.
lore.isIssuerUrl checks issuer URLs. Call with .Values.auth.
*/}}
{{- define "lore.validateAuthTier" -}}
{{- $oidc := .oidc | default dict -}}
{{- if and .authUrl .resourceClaim -}}
{{- fail "auth.authUrl and auth.resourceClaim are both set: with an authentication service the server asks it to authorize every request, and refuses resource_claim. Unset one." -}}
{{- end -}}
{{- $template := or $oidc.resourceTemplate $oidc.scopeTemplate -}}
{{- if and .resourceClaim (not $template) -}}
{{- fail "auth.resourceClaim needs auth.oidc.resourceTemplate or auth.oidc.scopeTemplate: it selects Tier 2, which authorizes each repository from a partition-scoped token, and the server refuses it unless clients ask for one through a template." -}}
{{- end -}}
{{- if and $template (not .resourceClaim) (not .authUrl) -}}
{{- fail "auth.oidc.resourceTemplate and auth.oidc.scopeTemplate need auth.resourceClaim or auth.authUrl: in Tier 1 the server never reads the partition-scoped tokens they ask for, and refuses them." -}}
{{- end -}}
{{- if $oidc.clientId -}}
{{- if and $oidc.resourceTemplate $oidc.scopeTemplate -}}
{{- fail "auth.oidc.resourceTemplate and auth.oidc.scopeTemplate are both set: the server takes one way to name a partition in a token request. Unset one." -}}
{{- end -}}
{{- if and $oidc.tokenExchangeIssuer (not $template) -}}
{{- fail "auth.oidc.tokenExchangeIssuer needs auth.oidc.resourceTemplate or auth.oidc.scopeTemplate: it issues the partition-scoped tokens clients ask for through a template, and the server refuses it without one." -}}
{{- end -}}
{{- range $key := list "resourceTemplate" "scopeTemplate" -}}
{{- $value := index $oidc $key -}}
{{- if and $value (not (contains "{id}" $value)) -}}
{{- fail (printf "auth.oidc.%s must contain {id}, which stands for the partition ID, got %q: the server refuses a template without it." $key $value) -}}
{{- end -}}
{{- end -}}
{{- if and $oidc.tokenExchangeIssuer (not (include "lore.isIssuerUrl" $oidc.tokenExchangeIssuer)) -}}
{{- fail (printf "auth.oidc.tokenExchangeIssuer must be an http or https URL with a host, got %q: the server refuses any other value." $oidc.tokenExchangeIssuer) -}}
{{- end -}}
{{- end -}}
{{- if and (or $oidc.clientId (not .jwksEndpoint)) (not (include "lore.isIssuerUrl" .issuer)) -}}
{{- fail (printf "auth.issuer must be an http or https URL with a host when auth.oidc.clientId is set or auth.jwksEndpoint is empty, got %q: the server reads it as the OIDC provider's issuer URL, and refuses any other value." .issuer) -}}
{{- end -}}
{{- end -}}

{{/*
"true" when a value is an http or https URL with a host, as lore-server's is_issuer_url
requires, and "" otherwise. Like the URL parser, it takes the scheme in any case, leading
control characters and spaces, tabs and newlines anywhere, and any number of slashes or
backslashes before the host. It doesn't check that the host and port are valid, as the
parser does.
*/}}
{{- define "lore.isIssuerUrl" -}}
{{- if regexMatch `^[\x00-\x20]*[Hh][\t\n\r]*[Tt][\t\n\r]*[Tt][\t\n\r]*[Pp][\t\n\r]*([Ss][\t\n\r]*)?:[\t\n\r/\\]*[^\t\n\r/\\?#]` (toString .) -}}
true
{{- end -}}
{{- end -}}

{{/*
DNS domain of the data pods' per-pod records: <pod>.<this domain> resolves to that
pod through the headless Service. Root context.
*/}}
{{- define "lore.dataPodDomain" -}}
{{- printf "%s-headless.%s.svc.cluster.local" (include "lore.fullname" .) .Release.Namespace -}}
{{- end -}}

{{/*
How a data pod names itself in [topology] self_address, which the server requires for
the fixed and consul topologies: "name" (its headless DNS name) for fixed and statefulset,
"ip" (its pod IP) for consul, empty when the server has no topology. Root context.
*/}}
{{- define "lore.selfAddressBy" -}}
{{- $provider := .Values.replication.topology.provider -}}
{{- if .Values.replication.enabled -}}
{{- if has $provider (list "fixed" "statefulset") -}}name{{- else if eq $provider "consul" -}}ip{{- end -}}
{{- end -}}
{{- end -}}

{{/*
True when the data pods find each other through the StatefulSet's own DNS names
(replication.topology.provider=statefulset). Root context.
*/}}
{{- define "lore.statefulsetTopology" -}}
{{- if and .Values.replication.enabled (eq .Values.replication.topology.provider "statefulset") -}}true{{- end -}}
{{- end -}}

{{/*
True when the composite store needs a replica factory: it is what turns topology
peers into replication targets, and the server rejects every peer refresh without
one. Root context.
*/}}
{{- define "lore.peersActive" -}}
{{- if and (has .Values.backend.type (list "aws" "edge")) .Values.replication.enabled (ne .Values.replication.topology.provider "none") -}}true{{- end -}}
{{- end -}}

{{/*
True when the pods mount the replication TLS Secret: for replication, and for an edge's
connection to its upstream. Root context.
*/}}
{{- define "lore.replicationTlsMounted" -}}
{{- if and .Values.replication.tls.secretName (or .Values.replication.enabled (eq .Values.backend.type "edge")) -}}true{{- end -}}
{{- end -}}

{{/*
The [topology.fixed] peer list as a TOML array. With provider=statefulset it lists
every data pod by its headless DNS name, then any fixed.peers; each pod drops its
own entry through LORE__TOPOLOGY__SELF_ADDRESS (see data-statefulset.yaml),
so one list serves every pod. Root context.
*/}}
{{- define "lore.fixedPeersToml" -}}
{{- $r := .Values.replication -}}
{{- $peers := list -}}
{{- if include "lore.statefulsetTopology" . -}}
{{- $fullname := include "lore.fullname" . -}}
{{- $domain := include "lore.dataPodDomain" . -}}
{{- range $i := until (int .Values.data.replicas) -}}
{{- $peers = append $peers (dict "address" (printf "%s-%d.%s" $fullname $i $domain) "port" $r.port "locality" "SameRegion") -}}
{{- end -}}
{{- end -}}
{{- range $p := $r.topology.fixed.peers -}}
{{- $peers = append $peers (dict "address" $p.address "port" ($p.port | default $r.port) "locality" ($p.locality | default "SameRegion")) -}}
{{- end -}}
[{{ range $i, $p := $peers }}{{ if $i }}, {{ end }}{ address = {{ $p.address | quote }}, port = {{ $p.port }}, locality = {{ $p.locality | quote }} }{{ end }}]
{{- end -}}

{{/*
Store tables for backend.type=aws: a composite immutable store (the /data cache in
front of S3), the DynamoDB mutable and lock stores, and their plugin settings.
Every block here opens its own table, so it can sit anywhere among the other
table blocks (see the TOML ORDERING INVARIANT on lore.serverHttpToml). Root context.
*/}}
{{- define "lore.awsStoreToml" -}}
{{- $aws := .Values.backend.aws -}}
[immutable_store]
mode = "composite"

[immutable_store.composite.local]
mode = "local"

[immutable_store.composite.local.local]
path = "/data"
flush_delay_seconds = {{ int $aws.cacheFlushDelaySeconds }}
{{- with (include "lore.storeGcToml" .Values.data.store) }}
{{ . }}
{{- end }}

[immutable_store.composite.durable]
mode = "aws"
{{- include "lore.replicaFactoryToml" . }}

[mutable_store]
mode = "aws"

[lock_store]
mode = "aws"

[plugins.aws.immutable_store]
s3_bucket = {{ $aws.s3Bucket | quote }}
dynamodb_fragments_table = {{ $aws.fragmentsTable | quote }}
dynamodb_fragment_state_table = {{ $aws.fragmentStateTable | quote }}
{{- with $aws.fragmentMetadataTable }}
dynamodb_fragment_metadata_table = {{ . | quote }}
{{- end }}
{{- with $aws.region }}
s3_region = {{ . | quote }}
dynamodb_region = {{ . | quote }}
{{- end }}
{{- if $aws.forceWrite }}
force_write = true
{{- end }}

[plugins.aws.mutable_store]
dynamodb_table = {{ $aws.mutableTable | quote }}
{{- with $aws.region }}
dynamodb_region = {{ . | quote }}
{{- end }}
{{- if $aws.forceWrite }}
force_write = true
{{- end }}

[plugins.aws.lock_store]
dynamodb_table = {{ $aws.locksTable | quote }}
{{- with $aws.causalLocksTable }}
causal_dynamodb_table = {{ . | quote }}
{{- end }}
{{- with $aws.region }}
dynamodb_region = {{ . | quote }}
{{- end }}
{{- end -}}

{{/*
The composite store's replica factory, for peers. Renders nothing without peers.
Root context.
*/}}
{{- define "lore.replicaFactoryToml" -}}
{{- $r := .Values.replication -}}
{{- if include "lore.peersActive" . }}

[immutable_store.composite.replica_factory]
client_message_buffer = {{ int $r.clientMessageBuffer }}
{{- if $r.tls.secretName }}
{{- with $r.tls.serverSni }}

[immutable_store.composite.replica_factory.tls]
server_sni = {{ . | quote }}
{{- end }}

[immutable_store.composite.replica_factory.tls.client_certs]
cert_file = "/etc/lore/replication-tls/{{ $r.tls.certKey }}"
pkey_file = "/etc/lore/replication-tls/{{ $r.tls.keyKey }}"
cert_chain = "/etc/lore/replication-tls/{{ $r.tls.caKey }}"
{{- end }}
{{- end }}
{{- end -}}

{{/*
The replication cert as a client cert block. Root context.
*/}}
{{- define "lore.replicationClientCertsToml" -}}
{{- $r := .Values.replication -}}
cert_file = "/etc/lore/replication-tls/{{ $r.tls.certKey }}"
pkey_file = "/etc/lore/replication-tls/{{ $r.tls.keyKey }}"
cert_chain = "/etc/lore/replication-tls/{{ $r.tls.caKey }}"
{{- end -}}

{{/*
Store tables for backend.type=edge: /data/cache in front of the upstream's replication
endpoint, the upstream as the mutable store, a local lock store, and forwarded requests.
Every block opens its own table (see the TOML ORDERING INVARIANT). Root context.
*/}}
{{- define "lore.edgeStoreToml" -}}
{{- $edge := .Values.backend.edge -}}
[immutable_store]
mode = "composite"

[immutable_store.composite.local]
mode = "local"

[immutable_store.composite.local.local]
path = "/data/cache"
flush_delay_seconds = {{ int $edge.cacheFlushDelaySeconds }}
{{- with (include "lore.storeGcToml" .Values.data.store) }}
{{ . }}
{{- end }}

[immutable_store.composite.durable]
mode = "replicated"

[immutable_store.composite.durable.replicated]
remote_url = {{ printf "quics://%s" $edge.upstreamInternalAddress | quote }}
periodic_client_refresh_secs = {{ int $edge.periodicClientRefreshSeconds }}
{{- with $edge.expectedRttMs }}
expected_rtt_ms = {{ int . }}
{{- end }}

[immutable_store.composite.durable.replicated.regenerate_retry]
initial_backoff_ms = {{ int $edge.regenerateRetry.initialBackoffMs }}
max_backoff_ms = {{ int $edge.regenerateRetry.maxBackoffMs }}
max_attempts = {{ int $edge.regenerateRetry.maxAttempts }}

[immutable_store.composite.durable.replicated.certs]
{{ include "lore.replicationClientCertsToml" . }}
{{- include "lore.replicaFactoryToml" . }}

[mutable_store]
mode = "remote"

[mutable_store.remote]
remote_url = {{ $edge.upstreamURL | quote }}

[lock_store]
mode = "local"

[server.grpc_public_services.forwarded_requests.client]
url = {{ printf "https://%s" $edge.upstreamInternalAddress | quote }}

[server.grpc_public_services.forwarded_requests.client.certs]
{{ include "lore.replicationClientCertsToml" . }}
{{- with $edge.forwardedRpcs }}

[server.grpc_public_services.forwarded_requests.enabled_rpcs]
{{- range $rpc := . }}
{{ $rpc }} = true
{{- end }}
{{- end }}
{{- end -}}
