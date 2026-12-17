export type Kind = 'text' | 'image' | 'video' | 'audio';
export type Operation = 'generate' | 'train';
export type Project = { id: string; name: string; revision: number };
export type Model = { gguf_quantizable?: boolean; gguf_has_experts?: boolean; gguf_precision?: string; speculative_unavailable?: Record<string,string>; workflow_eligible?: boolean; pipeline?: string; supports_media?: boolean; execution_available?: boolean; supports_thinking?: boolean; version_id?: string; source_model_id?: string; source_model_version_id?: string; quality_status?: string; quality_candidate_id?: string; quality_scope?: string; quality_plan_ref?: { evaluation_plan_id: string; evaluation_plan_digest: string; frozen_at: string }; id: string; name: string; format: string; path?: string; model_path?: string; status?: string; manifest_digest?: string; kind?: Kind; modality?: Kind; default_engine?: string; model_config?: { model_type?: string; hidden_size?: number; num_hidden_layers?: number; quantization?: unknown; quantization_config?: unknown }; conversion?: { quantization: { bits: number; group_size: number; mode: string }; source_weight_bytes: number; output_weight_bytes: number; independent_use: string }; source_attempt_id?: string };
export function preferredTextGpu(devices: Pick<Device, 'id' | 'free_bytes' | 'cuda_engines'>[]) {
  const byFree = [...devices].sort((a,b)=>(b.free_bytes ?? 0)-(a.free_bytes ?? 0));
  return byFree.find(d=>/^CUDA\d+$/.test(d.id) && (!d.cuda_engines || d.cuda_engines.includes('text'))) ?? byFree.find(d=>/^Vulkan\d+$/.test(d.id));
}
export function libraryModelKind(model: Model): Kind {
  return model.modality ?? model.kind ?? 'text';
}

export type Adapter = { id: string; name: string; status: string; base_model_id: string; base_model_version_id: string; base_manifest_digest: string; training_recipe_digest: string; manifest_digest: string; source_attempt_id: string };
export type Candidate = { id: string; adapter_id: string | null; candidate_type?: 'quantized_model'; model_id?: string; name: string; status: string; quality_status: string; quality_scope: string; evaluation_ids: string[] };
export type Dataset = { id: string; name: string; project_id?: string; schema?: string; sample_count?: number; status?: string; version_id?: string; manifest_digest?: string; report?: Record<string, unknown>; dataset_split_id?: string; dataset_split_role?: 'train' | 'validation'; source_dataset_id?: string };
export type DatasetSplitCounts = { input_samples: number; accepted_samples: number; excluded_samples: number; ignored_lines: number; source_groups: number; train_samples: number; validation_samples: number; train_groups: number; validation_groups: number; supervised_tokens: number; shifted_supervised_tokens: number };
export type DatasetSplitPreview = {
  source_version_id: string; source_manifest_digest: string; model_manifest_digest: string; check_identity_digest: string; tokenization_recipe_digest: string;
  tokenizer_files: Record<string, string>; recipe_implementation_sha256: string; exclusion_counts: Record<string, number>;
  token_labels_examples: { line: number; input_ids: number[]; labels: number[]; assistant_spans: { message_index: number; start: number; end: number }[]; supervised_tokens: number; shifted_supervised_tokens: number }[];
  max_samples: 3; new_files: number; new_bytes: number;
};
export type DatasetSplitPlan = {
  id: string; resource_type: 'dataset-split-plan'; project_id: string; created_at: string; updated_at: string;
  status: 'preparing' | 'cancelling' | 'ready' | 'blocked' | 'failed' | 'cancelled' | 'recovery_required' | 'applied';
  source_dataset_id: string; model_id: string; max_seq_length: number; split_seed: number; validation_fraction_bps: number;
  plan_digest: string | null; counts: DatasetSplitCounts | null; preview: DatasetSplitPreview | null; blocking: { code: string; message: string; line?: number; related_line?: number }[]; warnings: { code: string; message: string; line?: number; related_line?: number }[];
  applied_split_id: string | null; train_dataset_id: string | null; validation_dataset_id: string | null; stage_cleanup_status?: 'pending' | 'completed';
};
export type DatasetSplit = {
  id: string; resource_type: 'dataset-split'; project_id: string; created_at: string; status: 'ready'; schema_version: 1;
  plan_id: string; plan_digest: string; source_dataset_id: string; source_version_id: string; source_manifest_digest: string;
  model_id: string; model_manifest_digest: string; max_seq_length: number; split_seed: number; validation_fraction_bps: number;
  algorithm: 'source-group-sha256-v1'; check_identity_digest: string; tokenization_recipe_digest: string;
  split_digest: string; train_dataset_id: string; train_version_id: string; train_manifest_digest: string; validation_dataset_id: string; validation_version_id: string; validation_manifest_digest: string; counts: DatasetSplitCounts; manifest_digest: string;
};
export type DatasetSplitResult = { split: DatasetSplit; train_dataset: Dataset; validation_dataset: Dataset };
export type Runtime = { target_format?: string; imatrix_path?: string; prefix_cache?: boolean; structured_output?: boolean; output_template?: string; system_prompt?: string; speculative_mode?: string; speculative_draft_path?: string; device_selected_by_user?: boolean; cpu_threads?: number; precision?: 'bfloat16'; engine: string; device_id: string; seed: number; kv_precision?: 'auto' | 'f16' | 'q8' | 'q4'; prefill_step_size?: number; context_limit?: number; overflow?: 'reject'; stop?: string[]; stream?: boolean; thinking?: 'default' | 'enabled' | 'disabled'; max_tokens?: number; temperature?: number; top_p?: number; training_type?: string; update_method?: string; recipe_id?: string; steps?: number; learning_rate?: number; max_seq_length?: number; lora_rank?: number; lora_alpha?: number; num_layers?: number; batch_size?: number; gradient_accumulation?: number; optimizer?: string; weight_decay?: number; lora_dropout?: number; size?: number; width?: number; height?: number; image_count?: number; cfg?: number; frames?: number; fps?: number; voice?: string; speed?: number; sample_rate?: number };
export type Draft = { teacher_model_id?: string | null; execution_target_id?: string | null; candidate_model_id?: string | null; evaluation_kind?: 'quantized_model'; kind: Kind; operation: Operation | 'evaluate' | 'quantize' | 'merge' | 'distill' | 'convert'; model_id: string | null; dataset_id: string | null; adapter_id?: string | null; evaluation_plan_id?: string | null; checkpoint_id?: string | null; input: { prompt?: string; negative_prompt?: string; material_id?: string | null }; runtime: Runtime };
export type Task = { source_work_id?: string; source_attempt_id?: string; source_recipe_digest?: string; workflow_ref?: { workflow_run_id: string }; immutable_draft?: boolean; id: string; project_id: string; name: string; kind: Kind | 'export'; operation: Operation | 'export' | 'evaluate' | 'quantize' | 'merge' | 'distill' | 'convert' | 'transfer'; export_id?: string; draft_revision: number; draft: Draft; attempts?: Attempt[]; attempts_next_cursor?: string | null; latest_attempt?: Attempt; created_at?: string };
export type Attempt = { started_at?: string; completed_at?: string; performance?: Record<string, number>; executor_type?: string; remote_submission_started?: boolean; connection_state?: string; stop_status?: string; created_at?: string; id: string; task_id: string; project_id: string; state: string; state_version: number; compute_outcome?: string; collection_state?: string; collection_version?: number; output_manifest_ref?: { digest: string }; recovery_required?: boolean; last_event_sequence?: number; checkpoint_id?: string; output_text?: string; reasoning_text?: string; output_text_truncated?: boolean; phase?: string; progress?: number | null; snapshot?: Record<string, unknown>; effective_config?: Record<string, unknown>; result?: Record<string, unknown>; error?: { message: string }; terminal_reason?: string; allowed_actions?: string[]; saved_work_artifact_ids?: string[]; artifacts?: Artifact[] };
export type Artifact = { image_index?: number; seed?: number; id?: string; name?: string; size?: number; path?: string; sha256?: string; media_type?: string; text?: string };
export type Material = { id: string; name: string; kind: Kind; media_type: string; width?: number; height?: number; total_bytes: number; source_work_id?: string; source_attempt_id?: string };
export type RunEvent = { sequence: number; type: string; payload: Record<string, unknown>; created_at?: string };
export type CheckReport = { input_samples?: number; accepted_samples?: number; excluded_samples?: number; supervised_tokens?: number; exclusion_counts?: Record<string, number>; exclusions?: { line?: number; index?: number; code?: string; message?: string }[]; [key: string]: unknown };
export type Preflight = { execution_target?: { id: string; name: string; origin: string; executor_id: string }; upload_summary?: { files: { path: string; size: number; sha256: string }[]; total_bytes: number }; id?: string; preflight_id: string; can_submit: boolean; draft_revision?: number; blocking: { code?: string; message: string; field?: string }[]; warnings: { message: string }[]; effective_config?: Record<string, unknown>; check_report?: CheckReport; tokenization_recipe?: Record<string, unknown> };
export type Device = { cuda_engines?: string[]; logical_processors?: number; id: string; name: string; status?: string; engine?: string; memory_bytes?: number; free_bytes?: number; architecture?: string; details?: Record<string, unknown> };
export type Work = { project_id?: string; source_attempt?: string; favorite?: boolean; recipe?: Record<string, unknown>; revision?: number; current_revision_id?: string | null; id: string; name?: string; attempt_id: string; kind?: Kind; artifact_id?: string; media_type?: string; text?: string; text_truncated?: boolean; content?: string; artifacts?: Artifact[]; created_at?: string };
export type WorkRecipeView = { work: Work; recipe: Record<string, unknown>; source_work_id: string; source_attempt_id: string; source_recipe_digest: string };
export type TrainingParameterName = 'steps' | 'learning_rate' | 'max_seq_length' | 'lora_rank' | 'lora_alpha' | 'num_layers' | 'seed' | 'batch_size' | 'gradient_accumulation' | 'optimizer' | 'weight_decay' | 'lora_dropout';
export type TrainingParameter = { type: 'integer' | 'number' | 'string'; default: number | string; minimum?: number; maximum?: number; enum?: (number | string)[]; unit: string; editable: boolean };
export type TrainingContract = {
  schema_version: 'ailab-training-contract-v1'; id: string; kind: 'text'; operation: 'train'; engine: 'mlx' | 'transformers'; device_id: 'apple-gpu' | 'cuda:0'; execution_scope: 'local' | 'remote';
  model_constraint: string; training_type: 'sft'; update_method: 'lora'; recipe_id: 'qwen25-assistant-only-v1';
  source: { id: string; label: string; default_source: 'versioned_control_schema'; constraint_source: 'control_and_worker_intersection' };
  parameters: Record<TrainingParameterName, TrainingParameter>;
  application_policy: { applies_to: 'next_run'; restart_required: false; saved_values: 'preserve_and_validate'; conflicts: string[] };
  stopping: { mode: 'steps'; sample_order: 'file_cycle'; data_parallel_devices: number; effective_batch_size: number };
  verification: { device_execution: 'requires_preflight'; quality: 'not_implied' };
};
export type Capability = { kind: Kind; operation: Operation; supported: boolean; status: string; reason?: string; engine?: string; device_id?: string; training_contract?: TrainingContract };
export type ModelExecutionBoundary = { scope_semantics: string; process: string; os_sandbox: boolean; filesystem: string; network: string; credentials: string; custom_code: string };
export type ImportPlan = { id: string; plan_id?: string; path: string; name?: string; format?: string; trust_class?: string; loader?: string; execution_boundary?: ModelExecutionBoundary; manifest_digest?: string; plan_digest?: string; can_import?: boolean; issues?: { message: string; severity?: string; line?: number }[]; blocking?: { message: string; line?: number }[]; warnings?: { message: string }[]; file_count?: number; total_bytes?: number; sample_count?: number; schema?: string; [key: string]: unknown };
