{{/*
Name of the release. It is the name of the identity pool and the prefix of the clients.
*/}}
{{- define "identity-pool.name" -}}
{{- .Release.Name | trunc 58 | trimSuffix "-" }}
{{- end }}
