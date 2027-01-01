//! The handle of the application service shared between the root view and the desktop.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{
    SessionService,
    agents::AgentService,
    commands::{CommandsService, SnippetTransferFileService},
    configuration_changes::ConfigurationChangeService,
    configuration_directory::ConfigurationDirectoryService,
    configuration_sync::ConfigurationSyncService,
    connections::{
        KnownHostsRepository, RdpLaunchService, RdpLaunchStatusService, RemoteConnectionService,
        SerialPortService, SshConfigImportService,
        credentials::VaultKeyManagementService,
        management::HostManagementService,
        probe::ConnectionProbeService,
        rdp_session::{RdpSessionService, RdpSystemClipboardPort},
    },
    executor::ApplicationTaskExecutor,
    files::{
        FileService, clipboard_download::FileClipboardDownloadService, editor::FileEditorService,
    },
    mcp_runtime::McpRuntimeControl,
    operations::OperationsService,
    platform::{
        DesktopNotificationService, ExternalProtocolService, external_launch::ExternalLaunchService,
    },
    preferences::{ConfigurationValidationService, PreferencesService, ProfileService},
    sessions::{SerialDebugRegistry, logging::SessionLogService},
    transfers::TransferService,
    updates::UpdateService,
    workspace::{WorkspaceService, WorkspaceSessionService},
};
use kerminal_domain::files::FileEndpoint;

use crate::features::commands::CommandsConfigurationActions;
use kerminal_application::preferences::ThemeImportFileLoader;

/// It provides local startup information for the STDIO MCP framework, based on combined root projections. The UI does not attempt to detect the executable file path or process environment variables by itself.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpStdioLaunchInfo {
    pub command: String,
    pub config_root_override: Option<String>,
    /// When the combined root is initialized, it checks whether any executable files in the same directory are available. If any of them are missing, only a warning message will be displayed, and the system will continue to attempt to access those paths.
    pub executable_exists: bool,
}

/// The cloned interface dependencies are stored at the desktop combination level and injected uniformly during runtime.
#[derive(Clone)]
pub struct AppServices {
    /// The frozen contribution directory is provided by the group root. The view only queries metadata, and does not attempt to replace any configuration rules during operation.
    pub plugins: Arc<kerminal_application::plugins::PluginRegistry>,
    /// The capabilities of the plugin window are passed to the corresponding Root through bounded bridging. The background process does not directly hold any GPUI objects.
    pub plugin_ui: Option<Arc<super::PluginUiBridge>>,
    /// The native factory and command reuse the same instance routing and settings for use cases.
    pub external_plugin_runtime:
        Option<Arc<kerminal_application::plugin_runtime::PluginRuntimeService>>,
    /// The settings page shares the same view with tools and labels. This allows for seamless operation of the adapter and window bridging mechanisms.
    pub external_plugin_views: Option<crate::plugins::external::factories::ExternalViewServices>,
    pub external_plugin_settings:
        Option<kerminal_application::plugin_settings::PluginSettingsService>,
    pub external_plugins: Vec<Arc<kerminal_application::external_contributions::PreparedPlugin>>,
    pub plugin_events: Option<Arc<kerminal_application::plugin_host_api::PluginEventSubscriptions>>,
    /// Market installation only involves application use cases; windows only retain page entities, which are written to by the shared storage system.
    pub extensions: Option<Arc<kerminal_application::extensions::ExtensionsService>>,
    /// The factory only captures the application ports that are needed by each system. Instances are created in the corresponding windows as required, and cannot be mounted during assembly.
    pub content_factories: Vec<Arc<dyn crate::plugins::content::ContentFactory>>,
    /// The tool factory is injected along with the running ports. View instances are still created only when needed, within the respective windows.
    pub tool_factories: Vec<Arc<dyn crate::plugins::tools::ToolFactory>>,
    /// The form factory has been checked against the frozen configuration directory. The editing entities will be created in the corresponding windows as needed.
    pub host_form_factories: Arc<crate::plugins::host_forms::HostFormFactories>,
    /// The layout domain rules do not hold any view or session resources.
    pub workspace: WorkspaceService,
    /// A unique session registry shared with MCP and Agent.
    pub sessions: Arc<dyn SessionService>,
    /// Submit the application use cases to the unique Tokio runtime, avoiding GPUI threads from polling Tokio I/O.
    pub executor: ApplicationTaskExecutor,
    /// The file-based configuration shares the same storage system with the read-only recovery state.
    pub preferences: PreferencesService,
    /// The parsing of the default profile and platform shell is performed by the application use cases. The UI does not attempt to guess the startup program.
    pub profiles: ProfileService,
    /// The Vault key management capabilities are only exposed through application use cases; the panel does not have direct access to encrypted storage.
    pub vault_keys: Option<VaultKeyManagementService>,
    /// Screen sampling only starts after the user clicks on the color palette straw. The platform adapter manages the temporary system resources required for this process.
    pub screen_color_sampler:
        Option<Arc<dyn kerminal_application::preferences::color_sampler::ScreenColorSampler>>,
    /// Theme files can only be read in limited quantities through the application port. The panel only accepts results that have been imported.
    pub theme_import_loader: Option<Arc<dyn ThemeImportFileLoader>>,
    /// Files and transfer services are injected based on the combined root results; files that are missing will not be displayed as they cannot be used for operations.
    pub files: Option<FileService>,
    pub transfers: Option<TransferService>,
    /// The remote file system clipboard utilizes the same file service, transmission queue, and desktop system clipboard adapters.
    pub file_clipboard_download: Option<FileClipboardDownloadService>,
    /// The workspace v3 uses a CAS storage system to store data. Results from damaged or outdated versions cannot be automatically overwritten.
    pub workspace_sessions: Option<WorkspaceSessionService>,
    /// The log use cases created by sharing the desktop between the terminal toolbar and MCP do not require a separate log storage for the UI.
    pub session_logs: Option<SessionLogService>,
    /// The system notification policy is created by the composite root. The front-end suppression and gate control are shared within the same application service.
    pub notifications: Option<Arc<DesktopNotificationService>>,
    /// The allowlist and temporary target lifecycle are managed through the combination of external startup entry reuse mechanisms.
    pub external_launch: Option<ExternalLaunchService>,
    /// kerminal:// The status is retrieved from the application port. The current settings are not registered with the system during construction or retrieval processes.
    pub external_protocol: Option<ExternalProtocolService>,
    /// The reuse of use cases for file editing is managed by a unified FileService. Clumsy closures are intercepted by the root window.
    pub file_editor: Option<FileEditorService>,
    /// The first target for browsing in the file panel is explicitly specified by the combination of roots. The UI does not infer the host or working directory.
    pub initial_file_endpoint: Option<FileEndpoint>,
    /// The Command History, Snapshots, and Workflow pages now support injection of use cases created based on combination roots.
    pub commands: Option<Arc<CommandsService>>,
    /// The Commands panel displays the actual snippets used for combining root projections, along with the relevant validator commands.
    pub(crate) commands_configuration_actions: CommandsConfigurationActions,
    /// Both the fragment directory entry and the JSON file transmission are processed through the application port. The view does not handle any path-related I/O operations.
    pub configuration_directory: Option<ConfigurationDirectoryService>,
    pub snippet_transfer_files: Option<SnippetTransferFileService>,
    /// Both Commands and MCP use the same read-only configuration validation tool. TOML rules are not copied to the UI.
    pub configuration_validation: Option<ConfigurationValidationService>,
    /// Both host management and SSH connection setup utilize the same service instance with the combined root.
    pub hosts: Option<HostManagementService>,
    /// The plugin host shares the same storage and codec resources. The UI only receives controlled opening intentions.
    pub plugin_hosts: Option<kerminal_application::connections::host_types::PluginHostService>,
    pub remote_connections: Option<Arc<dyn RemoteConnectionService>>,
    /// If the connection detection is not saved, only short-lived use cases will be executed, and no configurations or secrets storage will be exposed to the interface.
    pub connection_probe: Option<Arc<ConnectionProbeService>>,
    /// Both SSH configuration verification and import processes utilize the same application port provided by the composite root. The wizard will connect to the necessary resources as needed.
    pub ssh_config_import: Option<Arc<dyn SshConfigImportService>>,
    /// Serial port enumeration is performed through the application port. In case of missing information, the device path can still be manually entered in the connection form.
    pub serial_ports: Option<Arc<SerialPortService>>,
    /// For serial port debugging, the actual devices are found based on sessions and generations, rather than being parsed by the UI based on device names.
    pub serial_debug: Option<Arc<dyn SerialDebugRegistry>>,
    /// Fingerprint verification only uses the atomic port of known_hosts, which is associated with combined root injections.
    pub known_hosts: Option<Arc<dyn KnownHostsRepository>>,
    pub rdp_launcher: Option<Arc<RdpLaunchService>>,
    /// The built-in session is provided by the composite root. If it is missing, the interface must not fall back to the external client.
    pub rdp_sessions: Option<Arc<RdpSessionService>>,
    /// The system clipboard is shared through an asynchronous interface. In the event of a failure, the RDP still supports using the GPUI clipboard.
    pub rdp_clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
    /// The RDP request status reuse utilizes the same launch source, preventing the panel from creating a second status hub by itself.
    pub rdp_launch_status: Option<Arc<dyn RdpLaunchStatusService>>,
    /// The Ops use case is explicitly applied to the target based on the selected HostId.
    pub operations: Option<Arc<OperationsService>>,
    /// The agent session use case only manages the agent lifecycle; the CLI terminal still operates through the shared SessionService.
    pub agents: Option<Arc<dyn AgentService>>,
    /// The MCP listener controller is the only entity responsible for managing desktop compositions. No second runtime is created within the UI.
    pub mcp_runtime: Option<Arc<dyn McpRuntimeControl>>,
    /// In the same directory `kerminal-mcp`, there is a startup path and an explicit root override, which allow the configuration page to generate native stdio configurations.
    pub mcp_stdio_launch: Option<McpStdioLaunchInfo>,
    /// When Git configuration synchronization is unavailable, the preference page will clearly indicate this situation, without any attempt to falsely display a synchronized state.
    pub configuration_sync: Option<ConfigurationSyncService>,
    /// Updates are only enabled when there is a properly built feed and signature adapter. In the absence of such components, the value remains None.
    pub update_service: Option<UpdateService>,
    /// Multiple configuration pages share the same watcher interface. Each panel only subscribes to the relative paths that belong to its own responsibility.
    pub configuration_changes: Option<ConfigurationChangeService>,
    /// It uses a unified parsing system for desktop platforms, specifically the BCP-47 locale. The UI does not directly probe process environment variables.
    pub system_locale: Option<String>,
}

impl AppServices {
    /// Inject the serial port debugging port bound to the generation, to avoid relying on infrastructure for the UI.
    ///
    /// @author kongweiguang
    pub fn with_serial_debug(mut self, service: Arc<dyn SerialDebugRegistry>) -> Self {
        self.serial_debug = Some(service);
        self
    }

    /// Topic import is only enabled when the host provides file reading capabilities, thereby reusing the verification process from the preference page.
    ///
    /// @author kongweiguang
    pub fn with_theme_import_loader(mut self, loader: Arc<dyn ThemeImportFileLoader>) -> Self {
        self.theme_import_loader = Some(loader);
        self
    }

    /// For the first time, trust is only established by writing information about the shared hosts to the `known_hosts` file. Additionally, atomic collision checks on the connection side are still applied.
    ///
    /// @author kongweiguang
    pub fn with_known_hosts(mut self, service: Arc<dyn KnownHostsRepository>) -> Self {
        self.known_hosts = Some(service);
        self
    }

    /// The import capability is provided by the desktop combination root. The interface does not automatically read the user’s SSH configuration files.
    ///
    /// @author kongweiguang
    pub fn with_ssh_config_import(mut self, service: Arc<dyn SshConfigImportService>) -> Self {
        self.ssh_config_import = Some(service);
        self
    }

    /// The configuration types are frozen in advance. The form only receives the services it actually needs, thereby avoiding the need to change the configuration rules during the creation of views.
    ///
    /// @author kongweiguang
    pub fn with_host_form_factories(
        mut self,
        factories: Arc<crate::plugins::host_forms::HostFormFactories>,
    ) -> Self {
        self.host_form_factories = factories;
        self
    }

    /// The same freezing declaration corresponds to a unique tool implementation; duplicate and missing declarations are verified by the composite root and the UI host.
    ///
    /// @author kongweiguang
    pub fn with_tool_factories(
        mut self,
        factories: Vec<Arc<dyn crate::plugins::tools::ToolFactory>>,
    ) -> Self {
        self.tool_factories = factories;
        self
    }

    /// Incorporates a one-time color extraction capability into the system. No additional platform APIs need to be introduced into the UI, nor is there any need for continuous screen capture processes.
    /// @author kongweiguang
    pub fn with_screen_color_sampler(
        mut self,
        sampler: Arc<dyn kerminal_application::preferences::color_sampler::ScreenColorSampler>,
    ) -> Self {
        self.screen_color_sampler = Some(sampler);
        self
    }

    /// It is required that the combination root explicitly provides core services, and any optional capabilities should be initialized to empty values. This prevents the need to create additional executors or detect resources through the interface.
    ///
    /// @author kongweiguang
    pub fn new(
        workspace: WorkspaceService,
        sessions: Arc<dyn SessionService>,
        executor: ApplicationTaskExecutor,
        preferences: PreferencesService,
        profiles: ProfileService,
    ) -> Self {
        Self {
            plugins: Arc::new(kerminal_application::plugins::PluginRegistry::default()),
            plugin_ui: None,
            external_plugin_runtime: None,
            external_plugin_views: None,
            external_plugin_settings: None,
            external_plugins: Vec::new(),
            plugin_events: None,
            extensions: None,
            content_factories: Vec::new(),
            tool_factories: Vec::new(),
            host_form_factories: Arc::default(),
            workspace,
            sessions,
            executor,
            preferences,
            profiles,
            vault_keys: None,
            screen_color_sampler: None,
            theme_import_loader: None,
            files: None,
            transfers: None,
            file_clipboard_download: None,
            workspace_sessions: None,
            session_logs: None,
            notifications: None,
            external_launch: None,
            external_protocol: None,
            file_editor: None,
            initial_file_endpoint: None,
            commands: None,
            commands_configuration_actions: CommandsConfigurationActions::default(),
            configuration_directory: None,
            snippet_transfer_files: None,
            configuration_validation: None,
            hosts: None,
            plugin_hosts: None,
            remote_connections: None,
            connection_probe: None,
            ssh_config_import: None,
            serial_ports: None,
            serial_debug: None,
            known_hosts: None,
            rdp_launcher: None,
            rdp_sessions: None,
            rdp_clipboard: None,
            rdp_launch_status: None,
            operations: None,
            agents: None,
            mcp_runtime: None,
            mcp_stdio_launch: None,
            configuration_sync: None,
            update_service: None,
            configuration_changes: None,
            system_locale: None,
        }
    }

    /// Configure the scanning process to use the same directory as the UI, so that legitimate types
    /// do not receive different availability conclusions from two different entries. By default, an
    /// empty directory is used for minimum host testing. In production environments, frozen
    /// built-in contributions must be explicitly installed.
    ///
    /// @author kongweiguang
    pub fn with_plugins(
        mut self,
        plugins: Arc<kerminal_application::plugins::PluginRegistry>,
    ) -> Self {
        self.plugins = plugins;
        self
    }

    /// Provide a content factory before the window is created; duplicate and missing references are
    /// rejected by both the composite root and the content host. The factory captures narrow ports
    /// to prevent plugins from indirectly accessing the entire application through the service
    /// container.
    ///
    /// @author kongweiguang
    pub fn with_content_factories(
        mut self,
        factories: Vec<Arc<dyn crate::plugins::content::ContentFactory>>,
    ) -> Self {
        self.content_factories = factories;
        self
    }

    /// Assign the use cases related to the combination root host plugins to the directory view; prevent the UI from creating configuration directories or running resources on its own.
    ///
    /// @author kongweiguang
    pub fn with_plugin_hosts(
        mut self,
        service: kerminal_application::connections::host_types::PluginHostService,
    ) -> Self {
        self.plugin_hosts = Some(service);
        self
    }

    /// A use case for browsing, transmitting, and editing assembly files, to avoid creating different file service instances at three different entry points.
    pub fn with_files(
        mut self,
        files: FileService,
        transfers: TransferService,
        initial_file_endpoint: FileEndpoint,
    ) -> Self {
        self.file_editor = Some(FileEditorService::new(files.clone()));
        self.files = Some(files);
        self.transfers = Some(transfers);
        self.initial_file_endpoint = Some(initial_file_endpoint);
        self
    }

    /// Install use cases for shared file downloads and system clipboard functionality; the Root role is only responsible for freezing requests and handling asynchronous notifications.
    ///
    /// @author kongweiguang
    pub fn with_file_clipboard_download(mut self, service: FileClipboardDownloadService) -> Self {
        self.file_clipboard_download = Some(service);
        self
    }

    /// Inject real snippet directories and read-only validation commands that have been escaped through the host shell.
    ///
    /// @author kongweiguang
    pub fn with_commands_configuration_actions(
        mut self,
        directory: Option<String>,
        validator_command: Option<String>,
    ) -> Self {
        self.commands_configuration_actions =
            CommandsConfigurationActions::new(directory, validator_command);
        self
    }

    /// When Root creates or updates CommandsView, it reads the same configuration actions, which are not included in the UI layout or command list.
    ///
    /// @author kongweiguang
    pub(crate) fn commands_configuration_actions(&self) -> CommandsConfigurationActions {
        self.commands_configuration_actions.clone()
    }

    /// Access to the unique workspace session storage; application restart and subsequent layout saving share the same revision of the gate.
    pub fn with_workspace_sessions(mut self, service: WorkspaceSessionService) -> Self {
        self.workspace_sessions = Some(service);
        self
    }

    /// Allow visible terminal logs to share the same logging service instance with MCP.
    pub fn with_session_logs(mut self, service: SessionLogService) -> Self {
        self.session_logs = Some(service);
        self
    }

    /// Inject a notification service at the root level to ensure that UI events reuse the same throttle and display state.
    pub fn with_notifications(mut self, service: Arc<DesktopNotificationService>) -> Self {
        self.notifications = Some(service);
        self
    }

    /// Allow the UI events to use the external startup allowlist and temporary target storage with combined roots.
    pub fn with_external_launch(mut self, service: ExternalLaunchService) -> Self {
        self.external_launch = Some(service);
        self
    }

    /// Use cases involving the injection of read-only states associated with protocols; registration and modification still require separate, explicit product entries.
    ///
    /// @author kongweiguang
    pub fn with_external_protocol(mut self, service: ExternalProtocolService) -> Self {
        self.external_protocol = Some(service);
        self
    }

    /// Only services with valid update ports will be injected into the system. “None” indicates that the system is in a state where no update sources are available.
    pub fn with_update_service(mut self, service: Option<UpdateService>) -> Self {
        self.update_service = service;
        self
    }

    /// A use case for commands created using the desktop combination root, to avoid the need for separate UI components or workflow executors.
    pub fn with_commands(mut self, commands: Arc<CommandsService>) -> Self {
        self.commands = Some(commands);
        self
    }

    /// The ability for users to explicitly request to open configuration directories is handled by Commands, thereby preventing any arbitrary commands from being executed during system startup.
    ///
    /// @author kongweiguang
    pub fn with_configuration_directory(mut self, service: ConfigurationDirectoryService) -> Self {
        self.configuration_directory = Some(service);
        self
    }

    /// For JSON files with limited injection capabilities, the system dialog box only needs to be used to select the path where the file is located.
    ///
    /// @author kongweiguang
    pub fn with_snippet_transfer_files(mut self, service: SnippetTransferFileService) -> Self {
        self.snippet_transfer_files = Some(service);
        self
    }

    /// Let Commands use the read-only validators shared by the combined root, rather than replicating the configuration validation logic.
    ///
    /// @author kongweiguang
    pub fn with_configuration_validation(
        mut self,
        service: ConfigurationValidationService,
    ) -> Self {
        self.configuration_validation = Some(service);
        self
    }

    /// Use the use case of injecting the shared vault key from the desktop combination root to avoid opening a separate storage instance in the preference panel.
    pub fn with_vault_keys(mut self, vault_keys: VaultKeyManagementService) -> Self {
        self.vault_keys = Some(vault_keys);
        self
    }

    /// Enable the connection panel to reuse already established host/configuration, SSH connections, and available RDP use cases.
    pub fn with_connections(
        mut self,
        hosts: HostManagementService,
        remote_connections: Arc<dyn RemoteConnectionService>,
        rdp_launcher: Option<Arc<RdpLaunchService>>,
    ) -> Self {
        self.hosts = Some(hosts);
        self.remote_connections = Some(remote_connections);
        self.rdp_launcher = rdp_launcher;
        self
    }

    /// A use case for creating a read-only connection through the injected composite root; the interface does not save drafts or directly writes to known_hosts.
    ///
    /// @author kongweiguang
    pub fn with_connection_probe_service(mut self, service: Arc<ConnectionProbeService>) -> Self {
        self.connection_probe = Some(service);
        self
    }

    /// Create a serial port enumeration use case using the injected composite root, to prevent direct UI access to the platform repository.
    ///
    /// @author kongweiguang
    pub fn with_serial_ports(mut self, service: Arc<SerialPortService>) -> Self {
        self.serial_ports = Some(service);
        self
    }

    /// The built-in session is injected independently from the external launcher, ensuring that callers can clearly distinguish between capability deficiencies and connection failures.
    ///
    /// @author kongweiguang
    pub fn with_rdp_sessions(mut self, service: Arc<RdpSessionService>) -> Self {
        self.rdp_sessions = Some(service);
        self
    }

    /// The Composite Root provides platform adapters. It does not create clipboard threads or handle runtime operations on its own.
    pub fn with_rdp_clipboard(mut self, service: Arc<dyn RdpSystemClipboardPort>) -> Self {
        self.rdp_clipboard = Some(service);
        self
    }

    /// Use a unique RDP status publishing source for multiple desktops, ensuring that the launch receipts and status subscriptions occur during the same runtime.
    pub fn with_rdp_launch_status(mut self, service: Arc<dyn RdpLaunchStatusService>) -> Self {
        self.rdp_launch_status = Some(service);
        self
    }

    /// Hand over the operational services created by the composite root to the workbench. This prevents RootView from attempting to infer information about remote hosts based on current tags.
    pub fn with_operations(mut self, operations: Arc<OperationsService>) -> Self {
        self.operations = Some(operations);
        self
    }

    /// Let the right rail Agent share the same running session registry with MCP and visible terminals.
    pub fn with_agents(mut self, agents: Arc<dyn AgentService>) -> Self {
        self.agents = Some(agents);
        self
    }

    /// Inject the unique MCP runtime control into the desktop environment. This ensures that both the status panel and the agent share the same listener owner.
    ///
    /// @author kongweiguang
    pub fn with_mcp_runtime(mut self, runtime: Arc<dyn McpRuntimeControl>) -> Self {
        self.mcp_runtime = Some(runtime);
        self
    }

    /// Inject the local stdio MCP startup information derived from the combined root elements. This prevents the UI from directly accessing the executable path or environment variables.
    ///
    /// @author kongweiguang
    pub fn with_mcp_stdio_launch(mut self, launch: Option<McpStdioLaunchInfo>) -> Self {
        self.mcp_stdio_launch = launch;
        self
    }

    /// The injection configuration synchronization use case; the panel only allows explicit fetch/pull/commit/push operations.
    pub fn with_configuration_sync(mut self, sync: ConfigurationSyncService) -> Self {
        self.configuration_sync = Some(sync);
        self
    }

    /// Send the same configuration change stream to each panel. The panels will filter it based on the path and cancel the subscription when it is terminated.
    pub fn with_configuration_changes(mut self, changes: ConfigurationChangeService) -> Self {
        self.configuration_changes = Some(changes);
        self
    }

    /// Inject the host's locale into the system. The System language mode will determine which of the supported bilingual languages to select for the product.
    pub fn with_system_locale(mut self, locale: String) -> Self {
        self.system_locale = Some(locale);
        self
    }
}
