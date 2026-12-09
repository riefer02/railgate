export interface paths {
    "/jobs": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Admit and start a job.
         * @description The runtime records the caller's tenant, subject, actor, and the parent
         *     gateway request. `Idempotency-Key` makes a retried admission return the
         *     same job with its original grant. A replay emits no additional admission evidence.
         *
         *     A job type in the deployment's approval policy is admitted as
         *     `awaiting_approval`; it does not run until an approver decides.
         */
        post: operations["createJob"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/{approvalId}/items/{actionId}/decision": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
                /** @description Deterministic action id (`job:step:index:payload_hash`). */
                actionId: components["parameters"]["ActionId"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Allow or deny one action in a manifest.
         * @description Requires the configured approver role. The request decision remains the
         *     release gate; an item denial blocks that action at consumption. Item
         *     decisions are append-only and single-use.
         */
        post: operations["decideApprovalItem"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/{approvalId}/items/{actionId}/reconcile": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
                /** @description Deterministic action id (`job:step:index:payload_hash`). */
                actionId: components["parameters"]["ActionId"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Record the verified result of an uncertain action on a terminal job.
         * @description Requires a tenant approver other than the requester. Verify the result
         *     against the target before submitting it. The append-only receipt
         *     resolves the retention hold for this attempt and leaves the job state
         *     unchanged. An executed record note requires its target receipt.
         */
        post: operations["reconcileApprovalAttempt"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/{approvalId}/revoke": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Revoke an action-bound approval.
         * @description Requires the configured approver role. Revocation is append-only. A
         *     waiting or queued job fails with `approval_revoked`; a running or
         *     terminal job is returned unchanged after the event is recorded.
         */
        post: operations["revokeApproval"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/jobs/{jobId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted durable job id. */
                jobId: components["parameters"]["JobId"];
            };
            cookie?: never;
        };
        /**
         * Read a job's status, progress, and outcome.
         * @description Jobs are visible to tenant approvers and to the requester with the original customer grant.
         */
        get: operations["getJob"];
        put?: never;
        post?: never;
        /**
         * Request cancellation.
         * @description The requester needs the original customer grant, and tenant approvers may cancel.
         *     Cancellation is idempotent: a terminal job is returned unchanged and
         *     does not emit a second event. It marks the job cancelled; a connector
         *     already running is not interrupted in v1, and its terminal write loses
         *     the lease fence.
         */
        delete: operations["cancelJob"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/jobs/{jobId}/approvals": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted durable job id. */
                jobId: components["parameters"]["JobId"];
            };
            cookie?: never;
        };
        /**
         * List the approval records attached to a job.
         * @description Requires the configured approver role. Returns the append-only request,
         *     decision, and consumption records for the job and tenant. Page with the
         *     `created_at`/`id` of the last record: pass `after` and `after_id`.
         */
        get: operations["listJobApprovals"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/events": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Export immutable approval lifecycle events.
         * @description Requires the tenant approver role. Save the last cursor after committing
         *     a page to the destination and use it to resume. An empty page can be
         *     retried with the same cursor. Events follow approval retention.
         */
        get: operations["exportApprovalEvents"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/reconciliation": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * List terminal jobs with consumed actions that lack a confirmed result.
         * @description Requires the tenant approver role. Results are ordered by consumption time, oldest first.
         */
        get: operations["listApprovalReconciliationQueue"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/export": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Export approval history for archival.
         * @description Requires the configured approver role. Returns approval records oldest
         *     first with an optional `after` cursor. Export is not a retention
         *     substitute; move the result to an append-only sink.
         */
        get: operations["exportApprovals"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * List approvals awaiting a decision.
         * @description Requires the configured approver role. Only requests whose job is still
         *     `awaiting_approval` and whose lifetime has not expired are returned.
         */
        get: operations["listPendingApprovals"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/approvals/{approvalId}/decision": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Allow or deny one approval request.
         * @description Requires the configured approver role. The requester cannot approve their
         *     own action. An allow moves the job to `queued`; a deny moves it to
         *     `failed` with `approval_denied`. The decision and job transition commit in
         *     one transaction, and a second decision conflicts.
         */
        post: operations["decideApproval"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
}
export type webhooks = Record<string, never>;
export interface components {
    schemas: {
        CreateJob: {
            /** @description The runtime's job type, for example `report.generate`. */
            type: string;
            /** @description Job-specific input. The runtime validates it per type. */
            input: Record<string, never>;
            /** @description The data partition this job may act on. */
            customer_id?: string | null;
        };
        ExecutionProvenance: {
            model_id: components["schemas"]["ExecutionIdentifier"];
            prompt_revision: components["schemas"]["ExecutionIdentifier"];
            policy_version: components["schemas"]["ExecutionIdentifier"];
        };
        ExecutionIdentifier: string;
        Job: {
            /**
             * Format: uuid
             * @description The runtime-minted durable job id.
             */
            id: string;
            type: string;
            state: components["schemas"]["JobState"];
            tenant_id: string;
            customer_id?: string | null;
            /** @description The user the job acts for. */
            subject?: string | null;
            /** @description The delegation chain, from the token. */
            actor?: components["schemas"]["Actor"] | null;
            /** @description The gateway request that admitted the job. */
            parent_request_id?: string | null;
            provenance?: components["schemas"]["ExecutionProvenance"];
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            updated_at: string;
            progress?: components["schemas"]["Progress"];
            /** @description A short terminal summary or a JSON-encoded field inventory without source values. */
            outcome?: string | null;
            error?: components["schemas"]["JobError"] | null;
        };
        /**
         * @description `queued`, `running`, and `awaiting_approval` are non-terminal.
         *     `succeeded`, `failed`, `cancelled`, and `expired` are terminal.
         * @enum {string}
         */
        JobState: "queued" | "running" | "awaiting_approval" | "succeeded" | "failed" | "cancelled" | "expired";
        Progress: {
            steps_completed?: number;
            steps_total?: number | null;
            current_step?: string | null;
        };
        JobError: {
            code: string;
            message: string;
        };
        Actor: {
            sub: string;
            iss?: string | null;
        };
        /** @enum {string} */
        RiskClass: "read" | "artifact_write" | "external_cost" | "sensitive";
        /** @enum {string} */
        ApprovalMode: "single" | "manifest";
        /** @enum {string} */
        Decision: "allow" | "deny";
        ActionIntent: {
            id: string;
            /** Format: uuid */
            job_id: string;
            step_id: string;
            action_index: number;
            tool_name: string;
            arguments: unknown;
            target?: string | null;
            risk_classes: components["schemas"]["RiskClass"][];
            /** @description The caller scopes bound to this action, if any. */
            scopes?: string[];
            payload_hash: string;
            policy_version: string;
            /** Format: date-time */
            created_at: string;
        };
        ApprovalRequest: {
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            job_id: string;
            tenant_id: string;
            customer_id?: string | null;
            mode: components["schemas"]["ApprovalMode"];
            manifest_hash: string;
            request_hash: string;
            requested_by: components["schemas"]["Actor"];
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            expires_at: string;
        };
        ApprovalItem: {
            action: components["schemas"]["ActionIntent"];
            item_index: number;
        };
        ApprovalDecision: {
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            approval_id: string;
            approver: components["schemas"]["Actor"];
            decision: components["schemas"]["Decision"];
            reason?: string | null;
            /** Format: date-time */
            decided_at: string;
            decision_hash: string;
        };
        ApprovalItemDecision: {
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            approval_id: string;
            action_id: string;
            approver: components["schemas"]["Actor"];
            decision: components["schemas"]["Decision"];
            reason?: string | null;
            /** Format: date-time */
            decided_at: string;
            decision_hash: string;
        };
        ApprovalConsumption: {
            /** Format: uuid */
            approval_id: string;
            action_id: string;
            attempt: number;
            /** Format: date-time */
            consumed_at: string;
        };
        RecordNoteReceipt: {
            /** Format: uuid */
            note_id: string;
            /** Format: uuid */
            record_id: string;
            tenant_id: string;
            customer_id: string;
            subject: string;
            /** Format: uuid */
            job_id: string;
            action_id: string;
            payload_hash: string;
            text_hash: string;
            /** Format: date-time */
            committed_at: string;
        };
        ApprovalEvent: {
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            approval_id: string;
            action_id?: string;
            /** @enum {string} */
            kind: "expired" | "revoked" | "outcome_succeeded" | "outcome_failed" | "outcome_unknown" | "reconciled_executed" | "reconciled_not_executed";
            actor?: components["schemas"]["Actor"] | null;
            reason?: string | null;
            error_code?: string | null;
            attempt?: number | null;
            /** Format: date-time */
            happened_at: string;
            event_hash: string;
        };
        ApprovalRecord: {
            request: components["schemas"]["ApprovalRequest"];
            items: components["schemas"]["ApprovalItem"][];
            decision?: components["schemas"]["ApprovalDecision"] | null;
            item_decisions: components["schemas"]["ApprovalItemDecision"][];
            consumptions: components["schemas"]["ApprovalConsumption"][];
            events: components["schemas"]["ApprovalEvent"][];
        };
        ApprovalSummary: {
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            job_id: string;
            tenant_id: string;
            customer_id?: string | null;
            mode: components["schemas"]["ApprovalMode"];
            requested_by: components["schemas"]["Actor"];
            item_count: number;
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            expires_at: string;
        };
        RevokeRequest: {
            reason?: string;
        };
        DecisionRequest: {
            decision: components["schemas"]["Decision"];
            reason?: string;
        };
        Error: {
            code: string;
            message: string;
            request_id?: string | null;
        };
    };
    responses: {
        /** @description The request body or headers are invalid. */
        BadRequest: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
        /** @description Missing or invalid credential. */
        Unauthorized: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
        /** @description The caller may not act on this job (tenant, customer grant, or scope). */
        Forbidden: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
        /** @description No such job for this caller. */
        NotFound: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
        /** @description The admission body exceeds the runtime limit. */
        PayloadTooLarge: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
        /** @description The job store or a dependency is unavailable. */
        ServiceUnavailable: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["Error"];
            };
        };
    };
    parameters: {
        /** @description The runtime-minted durable job id. */
        JobId: string;
        /** @description Deterministic action id (`job:step:index:payload_hash`). */
        ActionId: string;
        /** @description The runtime-minted approval request id. */
        ApprovalId: string;
        /**
         * @description Client-chosen key scoped to the caller. A replay with the same body
         *     returns the original job; a replay with a different body is `409`.
         */
        IdempotencyKey: string;
    };
    requestBodies: never;
    headers: never;
    pathItems: never;
}
export type $defs = Record<string, never>;
export interface operations {
    createJob: {
        parameters: {
            query?: never;
            header?: {
                /**
                 * @description Client-chosen key scoped to the caller. A replay with the same body
                 *     returns the original job; a replay with a different body is `409`.
                 */
                "Idempotency-Key"?: components["parameters"]["IdempotencyKey"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CreateJob"];
            };
        };
        responses: {
            /** @description Job accepted. Follow `Location`. */
            202: {
                headers: {
                    /** @description Canonical URL of the created job. */
                    Location?: string;
                    /** @description Durable job identifier returned for both creation and replay. */
                    "X-Runtime-Job-Id"?: string;
                    /** @description Whether this request created the job. */
                    "X-Runtime-Job-Created"?: boolean;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Job"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            /** @description The idempotency key was reused with a different request. */
            409: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            413: components["responses"]["PayloadTooLarge"];
            /** @description The tenant has reached its active-job limit. */
            429: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    decideApprovalItem: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
                /** @description Deterministic action id (`job:step:index:payload_hash`). */
                actionId: components["parameters"]["ActionId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["DecisionRequest"];
            };
        };
        responses: {
            /** @description Updated approval record. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApprovalRecord"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            /** @description The item was already decided, expired, or is not actionable. */
            409: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    reconcileApprovalAttempt: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
                /** @description Deterministic action id (`job:step:index:payload_hash`). */
                actionId: components["parameters"]["ActionId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": {
                    attempt: number;
                    /** @enum {string} */
                    outcome: "executed" | "not_executed";
                    reason: string;
                    target_receipt?: components["schemas"]["RecordNoteReceipt"];
                };
            };
        };
        responses: {
            /** @description Verification receipt. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApprovalEvent"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            /** @description The attempt is already resolved or is ineligible for reconciliation. */
            409: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    revokeApproval: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
            };
            cookie?: never;
        };
        requestBody?: {
            content: {
                "application/json": components["schemas"]["RevokeRequest"];
            };
        };
        responses: {
            /** @description Revocation recorded and the job failed if it was still waiting. */
            202: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Job"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            /** @description The approval was already revoked, expired, or is not actionable. */
            409: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    getJob: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted durable job id. */
                jobId: components["parameters"]["JobId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description The current job. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Job"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    cancelJob: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted durable job id. */
                jobId: components["parameters"]["JobId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Cancellation recorded. */
            202: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Job"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    listJobApprovals: {
        parameters: {
            query?: {
                /** @description Maximum number of records to return. */
                limit?: number;
                /** @description RFC 3339 timestamp of the last record on the previous page. */
                after?: string;
                /** @description Tie-breaker id for records sharing the `after` timestamp. */
                after_id?: string;
            };
            header?: never;
            path: {
                /** @description The runtime-minted durable job id. */
                jobId: components["parameters"]["JobId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Approval records for the job, oldest first. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApprovalRecord"][];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    exportApprovalEvents: {
        parameters: {
            query?: {
                after?: string;
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Approval lifecycle events in cursor order. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": {
                        cursor: string;
                        /** @description Stable identifier for archive deduplication. */
                        event_id: string;
                        /** Format: uuid */
                        approval_id: string;
                        /** Format: uuid */
                        job_id: string;
                        kind: string;
                        /** Format: date-time */
                        occurred_at: string;
                        detail: {
                            [key: string]: unknown;
                        };
                    }[];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    listApprovalReconciliationQueue: {
        parameters: {
            query?: {
                job_id?: string;
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Unresolved action attempts. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": {
                        /** Format: uuid */
                        job_id: string;
                        /** Format: uuid */
                        approval_id: string;
                        action_id: string;
                        attempt: number;
                        /** Format: date-time */
                        consumed_at: string;
                        /** @enum {string} */
                        job_state: "succeeded" | "failed" | "cancelled" | "expired";
                    }[];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    exportApprovals: {
        parameters: {
            query?: {
                limit?: number;
                /** @description RFC 3339 timestamp; return records created after it. */
                after?: string;
                /** @description Tie-breaker id for records sharing the `after` timestamp. */
                after_id?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Approval records for export. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApprovalRecord"][];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    listPendingApprovals: {
        parameters: {
            query?: {
                /** @description Maximum number of summaries to return. */
                limit?: number;
                /** @description RFC 3339 timestamp of the last summary on the previous page. */
                after?: string;
                /** @description Tie-breaker id for summaries sharing the `after` timestamp. */
                after_id?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Pending approvals for the caller's tenant, oldest first. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApprovalSummary"][];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            503: components["responses"]["ServiceUnavailable"];
        };
    };
    decideApproval: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description The runtime-minted approval request id. */
                approvalId: components["parameters"]["ApprovalId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["DecisionRequest"];
            };
        };
        responses: {
            /** @description Decision recorded and the job resumed or failed. */
            202: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Job"];
                };
            };
            400: components["responses"]["BadRequest"];
            401: components["responses"]["Unauthorized"];
            403: components["responses"]["Forbidden"];
            404: components["responses"]["NotFound"];
            /** @description The approval was already decided, expired, or is otherwise not actionable. */
            409: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Error"];
                };
            };
            503: components["responses"]["ServiceUnavailable"];
        };
    };
}
