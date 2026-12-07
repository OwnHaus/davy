# Send logs and traces over OpenTelemetry

Davy takes OTLP logs and traces over HTTP, in protobuf or JSON. Point the exporter at it with two environment variables:

<!-- e2e: skip, e2e/run.sh runs the OpenTelemetry exporters -->
```sh
export OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=https://davy.example.com/v1/logs
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $DAVY_LOG_KEY"
```

`DAVY_LOG_KEY` is the key in the project's DSN, the part between `://` and `@`. It is not a secret.

For traces, point the trace exporter at `/v1/traces` with the same header:

<!-- e2e: skip, e2e/traces.mjs sends OTLP traces -->
```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://davy.example.com/v1/traces
```

Davy serves `/v1/logs` and `/v1/traces`, not metrics. Point the metric exporter elsewhere or turn it off with `OTEL_METRICS_EXPORTER=none`.

`service.name` becomes the record's service, and the other resource attributes are kept as `resource.*` attributes, so `attributes.resource.deployment.environment:test` finds them.
