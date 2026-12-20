use std::sync::Arc;

use crate::executor::adapters::inbound::Executor;
use crate::executor::adapters::outbound::{
    FileSystemWriter, FoundryConfigWriter, SolidityGenerator,
};
use crate::executor::use_cases::ExecuteUseCase;
use crate::fuzzer::adapters::inbound::Fuzzer as FuzzerAdapter;
use crate::fuzzer::adapters::outbound::{FileSystemFuzzerOutput, ForgeRunner};
use crate::fuzzer::use_cases::RunFuzzerUseCase;
use crate::generator::adapters::inbound::{Generator, GeneratorSecurityAnalysis};
use crate::generator::adapters::outbound::{
    AgentHandoffClient, LiteLlmClient, LiteLlmGenerationAdapter,
    LiteLlmSecurityAnalysisAdapter,
};
use crate::generator::use_cases::GeneratorRunUseCase;
use crate::orchestrator::adapters::inbound::Orchestrator;
use crate::orchestrator::use_cases::RunSessionUseCase;
use crate::reader::adapters::inbound::Reader;
use crate::reader::adapters::outbound::{FileSystemReader, SolidityContractReader};
use crate::reader::use_cases::ReadUseCase;
use crate::reporter::adapters::inbound::Reporter;
use crate::reporter::adapters::outbound::TerminalOutput;
use crate::shared::models::{is_agent_model, SessionConfig};
use crate::shared::ports::OrchestratorPort;

pub struct CompositionRoot;

impl CompositionRoot {
    pub fn build(config: SessionConfig) -> Box<dyn OrchestratorPort> {
        let workspace = config.workspace_root.clone();
        let model = config.model.clone();
        let api_key = config.llm_key.clone();
        let prompt_mode = config.prompt_mode.clone();

        // Single shared LLM client — used by both the generator and the security analyzer.
        // `agent/...` models hand every call to an external coding agent through files in
        // `.fuzzming/agent_llm/` (no API key); anything else goes to the provider API.
        let llm_client: Arc<dyn crate::generator::ports::outbound::LlmClientPort> =
            if is_agent_model(&model) {
                let timeout_secs = std::env::var("FUZZMING_AGENT_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(3600);
                Arc::new(
                    AgentHandoffClient::new(
                        workspace.join(".fuzzming").join("agent_llm"),
                        std::time::Duration::from_secs(timeout_secs),
                    )
                    .expect("cannot create the .fuzzming/agent_llm handoff directory"),
                )
            } else {
                Arc::new(LiteLlmClient::new(
                    &model,
                    Some(api_key.as_str()),
                    Some(0.1),
                    config.max_tokens,
                    config.llm_timeout_secs,
                ))
            };

        // Generator: LLM-based test generation adapter.
        let generation_adapter = Box::new(LiteLlmGenerationAdapter::new(
            &model,
            &api_key,
            Arc::clone(&llm_client),
            prompt_mode,
        ));
        let generator_use_case = Box::new(GeneratorRunUseCase::new(generation_adapter));
        let generator = Box::new(Generator::new(generator_use_case));

        // Fuzzer: Foundry-based test runner and output sink.
        let forge_runner = Box::new(ForgeRunner::new(workspace.clone()));
        let fuzzer_output = Box::new(FileSystemFuzzerOutput::new(workspace.clone()));
        let fuzzer_use_case = Box::new(RunFuzzerUseCase::new(
            forge_runner,
            fuzzer_output,
            workspace.clone(),
        ));
        let fuzzer = Box::new(FuzzerAdapter::new(fuzzer_use_case));

        // Executor: writes Solidity test files and Foundry configuration to disk.
        let fs_writer = FileSystemWriter::new(workspace.clone());
        let code_generator = Arc::new(SolidityGenerator);
        let config_writer = Arc::new(FoundryConfigWriter);
        let executor_use_case = Box::new(ExecuteUseCase::new(
            fs_writer,
            code_generator,
            config_writer,
        ));
        let executor = Box::new(Executor::new(executor_use_case));

        // Reader: reads and parses Solidity source contracts from the filesystem.
        let fs_reader = Arc::new(FileSystemReader::new(workspace.clone()));
        let contract_reader = Arc::new(SolidityContractReader::new(fs_reader.clone()));
        let reader_use_case = Box::new(ReadUseCase::new(contract_reader, fs_reader));
        let reader = Box::new(Reader::new(reader_use_case));

        let output: Box<dyn crate::reporter::ports::outbound::OutputPort> =
            Box::new(TerminalOutput::new());
        let reporter = Box::new(Reporter::new(output));

        // Security analyzer: outbound adapter → inbound adapter, keeping the boundary inside the generator component.
        let analysis_gateway =
            Box::new(LiteLlmSecurityAnalysisAdapter::new(Arc::clone(&llm_client)));
        let security_analyzer = Box::new(GeneratorSecurityAnalysis::new(analysis_gateway));

        // Orchestrator: coordinates the full multi-contract fuzzing session.
        let run_session = Box::new(
            RunSessionUseCase::new(generator, fuzzer, executor, reporter, reader)
                .with_security_analyzer(security_analyzer),
        );
        Box::new(Orchestrator::new(run_session))
    }
}
