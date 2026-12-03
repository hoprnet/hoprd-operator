{{/*
Expand the name of the chart.
*/}}
{{- define "hoprd-operator.name" -}}
{{- .Chart.Name | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
We truncate at 63 chars because some Kubernetes name fields are limited to this (by the DNS naming spec).
If release name contains chart name it will be used as a full name.
*/}}
{{- define "hoprd-operator.fullname" -}}
{{- if contains .Chart.Name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{/*
Name of the ServiceAccount of the operator pods. Kept apart from the fullname, which is also the name of the built-in Gateway
and of the Envoy proxy resources that Envoy Gateway creates in this namespace.
*/}}
{{- define "hoprd-operator.serviceAccountName" -}}
{{- printf "%s-operator" (include "hoprd-operator.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Name of the ServiceAccount, Deployment and Service of the Envoy proxy of the built-in Gateway
*/}}
{{- define "hoprd-operator.proxyName" -}}
{{- printf "%s-envoy-proxy" (include "hoprd-operator.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "hoprd-operator.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Default labels
*/}}
{{- define "hoprd-operator.labels" -}}
helm.sh/chart: {{ include "hoprd-operator.chart" . }}
app.kubernetes.io/component: operator
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/name: {{ .Release.Name }}
app.kubernetes.io/instance: {{ include "hoprd-operator.name" . }}

{{- end }}


{{/*
Keel annotations of the operator Deployments, so the images are updated automatically when a tag changes
*/}}
{{- define "hoprd-operator.keelAnnotations" -}}
{{- if .Values.hoprdOperator.keel.enabled }}
keel.sh/policy: {{ .Values.hoprdOperator.keel.policy | quote }}
keel.sh/match-tag: "true"
{{- end }}
{{- end }}
