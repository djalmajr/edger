{{/*
Expand the name of the chart.
*/}}
{{- define "edger.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "edger.fullname" -}}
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
Immutable image reference. A digest takes precedence over the mutable tag.
*/}}
{{- define "edger.image" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) -}}
{{- end -}}
{{- end }}

{{/*
Common labels.
*/}}
{{- define "edger.labels" -}}
app: {{ include "edger.name" . }}
app.kubernetes.io/name: {{ include "edger.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{- end }}

{{/*
Selector labels.
*/}}
{{- define "edger.selectorLabels" -}}
app: {{ include "edger.name" . }}
app.kubernetes.io/name: {{ include "edger.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Secret name that contains the file-backed root key.
*/}}
{{- define "edger.rootKeySecretName" -}}
{{- if .Values.rootKey.existingSecret -}}
{{- .Values.rootKey.existingSecret -}}
{{- else -}}
{{- printf "%s-root-key" (include "edger.fullname" .) -}}
{{- end -}}
{{- end }}

{{/*
Absolute path passed to EDGER_ROOT_KEY_FILE.
*/}}
{{- define "edger.rootKeyFilePath" -}}
{{- printf "%s/%s" .Values.rootKey.mountPath .Values.rootKey.fileName -}}
{{- end }}

{{/* Existing initial root password Secret, mounted only when configured. */}}
{{- define "edger.rootPasswordFilePath" -}}
{{- "/var/run/secrets/edger-console-root/password" -}}
{{- end }}

{{/*
Directory where the existing Tenancit token Secret is mounted read-only.
Fixed on purpose: the token path is not an operator-facing setting.
*/}}
{{- define "edger.tenancitTokenMountPath" -}}
{{- "/var/run/secrets/edger-tenancit" -}}
{{- end }}

{{/*
Absolute path passed to EDGER_TENANCIT_TOKEN_FILE. The Secret content never
enters the ConfigMap, release values or logs.
*/}}
{{- define "edger.tenancitTokenFilePath" -}}
{{- printf "%s/token" (include "edger.tenancitTokenMountPath" .) -}}
{{- end }}

{{/*
Fixed directory where the existing app-secrets master key Secret is mounted
read-only (EDG-38). Fixed on purpose: the key path is not an operator-facing
setting.
*/}}
{{- define "edger.appSecretsKeyMountPath" -}}
{{- "/var/run/secrets/edger-app-secrets" -}}
{{- end }}

{{/*
Absolute path passed to EDGER_SECRETS_KEY_FILE. The master key content (32
bytes, base64 or raw) never enters the ConfigMap, release values or logs.
*/}}
{{- define "edger.appSecretsKeyFilePath" -}}
{{- printf "%s/%s" (include "edger.appSecretsKeyMountPath" .) .Values.appSecrets.keySecret.key -}}
{{- end }}

{{/*
O valor de uma chave como texto para o ambiente. O Helm lê todo número do YAML
como float64, e `quote` escreve 1200000 como "1.2e+06", que o binário não lê.
*/}}
{{- define "edger.envValue" -}}
{{- if and (kindIs "float64" .) (eq (floor .) .) -}}
{{- printf "%.0f" . -}}
{{- else if not (kindIs "invalid" .) -}}
{{- toString . -}}
{{- end -}}
{{- end }}

{{/*
"true" when an update starts the new pod before it stops the old one. A missing
value (an upgrade with --reuse-values from an older chart) is the default.
*/}}
{{- define "edger.rollingUpdate" -}}
{{- eq (toString (default "Recreate" .Values.updateStrategy)) "RollingUpdate" -}}
{{- end }}

{{/*
Seconds between the end of a pod in the Service and its signal.
*/}}
{{- define "edger.preStopSeconds" -}}5{{- end }}

{{/*
Workers are persisted on one PVC while the routing index remains process-local.
Two instances work together only while one replaces the other (one leads); two
permanent replicas remain unsafe until worker distribution is coordinated.
*/}}
{{- define "edger.validate" -}}
{{- $updateStrategy := toString (default "Recreate" .Values.updateStrategy) -}}
{{- if not (has $updateStrategy (list "Recreate" "RollingUpdate")) -}}
{{- fail (printf "updateStrategy deve ser Recreate ou RollingUpdate; recebido: %q" $updateStrategy) -}}
{{- end -}}
{{- if eq $updateStrategy "RollingUpdate" -}}
{{- if and .Values.managedDatabase.enabled (not .Values.userWorkers.persistence.enabled) -}}
{{- fail "updateStrategy=RollingUpdate com managedDatabase.enabled exige userWorkers.persistence.enabled: a trava da líder fica no volume dos workers, e sem ele as duas instâncias alterariam o mesmo ledger" -}}
{{- end -}}
{{- if contains "EDGER_HTTP_DRAIN_MS" (toYaml .Values.extraEnv) -}}
{{- fail "com updateStrategy=RollingUpdate, use httpDrainMs em vez de EDGER_HTTP_DRAIN_MS em extraEnv: o prazo entra na conta de terminationGracePeriodSeconds" -}}
{{- end -}}
{{- if and (kindIs "string" .Values.httpDrainMs) (not (regexMatch "^(0|[1-9][0-9]*)?$" .Values.httpDrainMs)) -}}
{{- fail (printf "httpDrainMs deve ser um inteiro em milissegundos com updateStrategy=RollingUpdate; recebido: %q" .Values.httpDrainMs) -}}
{{- end -}}
{{- /* Teto da saída do binário: drenagem HTTP (10 s por padrão) + 27 s de cron, pool, bundle e log. */ -}}
{{- $drain := max 10 (div (add (int64 .Values.httpDrainMs) 999) 1000) -}}
{{- $needed := add (int (include "edger.preStopSeconds" .)) $drain 27 -}}
{{- if lt (int64 .Values.terminationGracePeriodSeconds) $needed -}}
{{- fail (printf "terminationGracePeriodSeconds deve ser pelo menos %d com updateStrategy=RollingUpdate (preStop de %s s + drenagem HTTP de %d s + 27 s de encerramento); recebido: %v" $needed (include "edger.preStopSeconds" .) $drain .Values.terminationGracePeriodSeconds) -}}
{{- end -}}
{{- end -}}
{{- if .Values.managedDatabase.enabled -}}
{{- if not .Values.appSecrets.enabled -}}
{{- fail "managedDatabase requires appSecrets.enabled=true" -}}
{{- end -}}
{{- $db := .Values.managedDatabase -}}
{{- range $field, $value := dict "adminUrl" $db.adminUrl "userUrl" $db.userUrl "adminKeySecret.name" $db.adminKeySecret.name "adminKeySecret.key" $db.adminKeySecret.key "signerKeySecret.name" $db.signerKeySecret.name "signerKeySecret.key" $db.signerKeySecret.key "budgetBytes" $db.budgetBytes -}}
{{- if not (trim (toString $value)) -}}
{{- fail (printf "managedDatabase.%s is required when enabled" $field) -}}
{{- end -}}
{{- end -}}
{{- $uid := .Values.podSecurityContext.runAsUser -}}
{{- $gid := .Values.podSecurityContext.runAsGroup -}}
{{- if hasKey .Values.securityContext "runAsUser" -}}
{{- $uid = .Values.securityContext.runAsUser -}}
{{- end -}}
{{- if hasKey .Values.securityContext "runAsGroup" -}}
{{- $gid = .Values.securityContext.runAsGroup -}}
{{- end -}}
{{- if or (le (int $uid) 0) (le (int $gid) 0) (ne (int $gid) (int .Values.podSecurityContext.fsGroup)) -}}
{{- fail "managedDatabase requires a non-root runAsUser and runAsGroup equal to podSecurityContext.fsGroup" -}}
{{- end -}}
{{- end -}}

{{- if and .Values.consoleAuth.rootPasswordSecret.name (not .Values.consoleAuth.rootPasswordSecret.key) -}}
{{- fail "consoleAuth.rootPasswordSecret.key é obrigatório quando consoleAuth.rootPasswordSecret.name está configurado" -}}
{{- end -}}
{{- if ne (int .Values.replicaCount) 1 -}}
{{- fail "replicaCount deve ser 1: os workers ficam no PVC, mas o índice de roteamento é mantido em memória por processo; múltiplas réplicas são não determinísticas até existir distribuição/coordenação de workers. Duas instâncias só convivem durante uma atualização, com updateStrategy=RollingUpdate" -}}
{{- end -}}
{{- if .Values.hpa.enabled -}}
{{- fail "hpa.enabled deve ser false: o autoscaling criaria múltiplas réplicas com índices de workers independentes; habilite HPA somente após implementar distribuição/coordenação de workers. Duas instâncias só convivem durante uma atualização, com updateStrategy=RollingUpdate" -}}
{{- end -}}
{{- if .Values.appSecrets.enabled -}}
{{- if not .Values.appSecrets.keySecret.name -}}
{{- fail "appSecrets.keySecret.name é obrigatório com appSecrets.enabled=true: crie antes o Secret existente com a chave mestra do cofre (32 bytes, base64 ou raw)" -}}
{{- end -}}
{{- if not .Values.appSecrets.keySecret.key -}}
{{- fail "appSecrets.keySecret.key é obrigatório com appSecrets.enabled=true: informe a chave do Secret que contém a chave mestra" -}}
{{- end -}}
{{- end -}}
{{- with .Values.externalSecrets -}}
{{- if .enabled -}}
{{- if not $.Values.appSecrets.enabled -}}
{{- fail "externalSecrets requires appSecrets.enabled=true: the references are in the vault of EdgeR" -}}
{{- end -}}
{{- if not .url -}}
{{- fail "externalSecrets.url is required when enabled" -}}
{{- end -}}
{{- if eq (empty .kubernetes.role) (empty .tokenSecret.name) -}}
{{- fail "externalSecrets needs exactly one of kubernetes.role and tokenSecret.name" -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if .Values.tenantRouting.enabled -}}
{{- if not .Values.tenantRouting.tenancit.identifyUrl -}}
{{- fail "tenantRouting.tenancit.identifyUrl é obrigatório com tenantRouting.enabled=true: informe a URL HTTPS exata do endpoint /v1/identify do Tenancit no cluster real" -}}
{{- end -}}
{{- if not .Values.tenantRouting.tenancit.tokenSecret.name -}}
{{- fail "tenantRouting.tenancit.tokenSecret.name é obrigatório com tenantRouting.enabled=true: crie antes o Secret existente com o token do API client tenant:identify" -}}
{{- end -}}
{{- if not .Values.tenantRouting.tenancit.tokenSecret.key -}}
{{- fail "tenantRouting.tenancit.tokenSecret.key é obrigatório com tenantRouting.enabled=true: informe a chave do Secret que contém o token" -}}
{{- end -}}
{{- $tenantUrl := urlParse .Values.tenantRouting.tenancit.identifyUrl -}}
{{- if not $tenantUrl.host -}}
{{- fail "tenantRouting.tenancit.identifyUrl deve incluir um hostname Tenancit válido" -}}
{{- end -}}
{{- $tenantHostname := $tenantUrl.hostname | default $tenantUrl.host -}}
{{- $loopback := or (eq $tenantHostname "localhost") (eq $tenantHostname "127.0.0.1") (eq $tenantHostname "::1") -}}
{{- if and (ne $tenantUrl.scheme "https") (not (and (eq $tenantUrl.scheme "http") $loopback)) -}}
{{- fail "tenantRouting.tenancit.identifyUrl deve ser HTTPS no cluster real (HTTP é aceito apenas em loopback)" -}}
{{- end -}}
{{- /* urlParse.host inclui ":porta"; a porta, quando presente, deve ser numérica. */ -}}
{{- $tenantPort := "" -}}
{{- $bracketed := printf "[%s]" $tenantHostname -}}
{{- if eq $tenantUrl.host $tenantHostname -}}
{{- else if hasPrefix $bracketed $tenantUrl.host -}}
{{- $tenantPort = trimPrefix $bracketed $tenantUrl.host -}}
{{- else if hasPrefix $tenantHostname $tenantUrl.host -}}
{{- $tenantPort = trimPrefix $tenantHostname $tenantUrl.host -}}
{{- else -}}
{{- fail "tenantRouting.tenancit.identifyUrl deve incluir um hostname Tenancit válido" -}}
{{- end -}}
{{- if and $tenantPort (not (regexMatch "^:([0-9]+)?$" $tenantPort)) -}}
{{- fail "tenantRouting.tenancit.identifyUrl tem porta inválida: use host loopback com porta numérica ou sem porta" -}}
{{- end -}}
{{- $tenantPortDigits := trimPrefix ":" $tenantPort -}}
{{- if or (gt (len $tenantPortDigits) 5) (and $tenantPortDigits (gt (atoi $tenantPortDigits) 65535)) -}}
{{- fail "tenantRouting.tenancit.identifyUrl tem porta inválida: use host loopback com porta numérica ou sem porta" -}}
{{- end -}}
{{- if ne $tenantUrl.path "/v1/identify" -}}
{{- fail "tenantRouting.tenancit.identifyUrl deve apontar para o path exato /v1/identify, sem query, fragment ou userinfo" -}}
{{- end -}}
{{- if or $tenantUrl.query $tenantUrl.fragment $tenantUrl.userinfo -}}
{{- fail "tenantRouting.tenancit.identifyUrl deve apontar para o path exato /v1/identify, sem query, fragment ou userinfo" -}}
{{- end -}}
{{- end -}}
{{- end }}
