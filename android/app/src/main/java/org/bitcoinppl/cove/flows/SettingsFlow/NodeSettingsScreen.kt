package org.bitcoinppl.cove.flows.SettingsFlow

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.SearchOff
import androidx.compose.material.icons.filled.VpnLock
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.bitcoinppl.cove.NodeDiscoveryManager
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TorManager
import org.bitcoinppl.cove.ui.theme.MaterialSpacing
import org.bitcoinppl.cove.views.MaterialDivider
import org.bitcoinppl.cove.views.MaterialSection
import org.bitcoinppl.cove.views.MaterialSettingsItem
import org.bitcoinppl.cove.views.SectionHeader
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove_core.ApiType
import org.bitcoinppl.cove_core.CertificateFingerprint
import org.bitcoinppl.cove_core.CustomNodeSave
import org.bitcoinppl.cove_core.DiscoveredNode
import org.bitcoinppl.cove_core.NodeDiscoveryException
import org.bitcoinppl.cove_core.NodeDiscoveryState
import org.bitcoinppl.cove_core.Node
import org.bitcoinppl.cove_core.NodeSelection
import org.bitcoinppl.cove_core.NodeSelector
import org.bitcoinppl.cove_core.NodeSelectorException
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SettingsRoute
import org.bitcoinppl.cove_core.TorMode

private const val TAG = "NodeSettings"

/** A node whose certificate Cove couldn't verify, waiting for the user to compare its fingerprint */
private data class UntrustedCertificate(
    val node: Node,
    val fingerprint: CertificateFingerprint,
)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun NodeSettingsScreen(
    app: org.bitcoinppl.cove.AppManager,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val discovery = remember(context) { NodeDiscoveryManager(context) }
    DisposableEffect(discovery) {
        onDispose { discovery.close() }
    }

    val nodeSelector = remember { NodeSelector() }
    val torManager = remember { TorManager.getInstance() }
    val scope = rememberCoroutineScope()
    val snackbarHostState = remember { SnackbarHostState() }

    var presetNodes by remember { mutableStateOf(nodeSelector.presetNodes()) }
    var selectedNodeSelection by remember { mutableStateOf(nodeSelector.selectedNode()) }

    // the form is saved with the screen, so it's still filled in after a trip to the Tor screen
    var selectedRow by rememberSaveable(stateSaver = NodeRowSelection.Saver) {
        mutableStateOf(NodeRowSelection.of(selectedNodeSelection))
    }
    var customUrl by rememberSaveable { mutableStateOf("") }
    var customNodeName by rememberSaveable { mutableStateOf("") }

    var isLoading by remember { mutableStateOf(false) }
    var isTurningOnTor by remember { mutableStateOf(false) }
    var showErrorDialog by remember { mutableStateOf(false) }
    var untrustedCertificate by remember { mutableStateOf<UntrustedCertificate?>(null) }
    var errorMessage by remember { mutableStateOf("") }
    var errorTitle by remember { mutableStateOf("") }

    // compute all string resources at composable level
    val customElectrum = stringResource(R.string.node_custom_electrum)
    val customEsplora = stringResource(R.string.node_custom_esplora)
    val successConnected = stringResource(R.string.node_success_connected)
    val successConnectedThroughTor = stringResource(R.string.node_success_connected_through_tor)
    val successSaved = stringResource(R.string.node_success_saved)
    val successSavedThroughTor = stringResource(R.string.node_success_saved_through_tor)
    val successSavedTorOn = stringResource(R.string.node_success_saved_tor_on)
    val errorTorTitle = stringResource(R.string.node_error_tor_title)
    val errorTitleDefault = stringResource(R.string.node_error_title)
    val errorNotFound = stringResource(R.string.node_error_not_found)
    val errorConnectionFailed = stringResource(R.string.node_error_connection_failed)
    val errorConnectionMessage = stringResource(R.string.node_error_connection_message)
    val errorUnknown = stringResource(R.string.node_error_unknown)
    val errorUrlEmpty = stringResource(R.string.node_error_url_empty)
    val errorParseTitle = stringResource(R.string.node_error_parse_title)
    val errorParseMessage = stringResource(R.string.node_error_url_invalid)
    val certificateChangedTitle = stringResource(R.string.node_certificate_changed_title)
    val certificateChangedMessage = stringResource(R.string.node_certificate_changed_message)
    val errorCertificateRead = stringResource(R.string.node_error_certificate_read)

    val customElectrumRow = NodeRowSelection.Custom(ApiType.ELECTRUM)
    val customEsploraRow = NodeRowSelection.Custom(ApiType.ESPLORA)

    // the api the custom form saves as, which only a custom row decides
    val customApiType: ApiType? = (selectedRow as? NodeRowSelection.Custom)?.apiType
    val showCustomFields = customApiType != null

    // a .onion URL while Tor is off saves by turning on Tor first, which the form says up front;
    // reading the Tor mode here asks again once the user picks a mode on the Tor screen
    val torMode = torManager.mode

    // a node on the local network connects directly even with Tor on, so the footer says so
    val nodeConnectsDirectly =
        remember(selectedNodeSelection, torMode) {
            !nodeSelector.connectsThroughTor(selectedNodeSelection.toNode())
        }
    val customNodeSave =
        if (customApiType == null || customUrl.isEmpty()) {
            CustomNodeSave.SAVE
        } else {
            nodeSelector.customNodeSave(customUrl, customApiType)
        }

    fun openTor() {
        app.pushRoute(Route.Settings(SettingsRoute.Tor))
    }

    fun openTorProxy() {
        app.pushRoute(Route.Settings(SettingsRoute.TorProxy))
    }

    // pull a fresh snapshot because NodeSelector mutates persisted node settings directly
    fun refreshNodeState() {
        NodeSelector().use { refreshedNodeSelector ->
            presetNodes = refreshedNodeSelector.presetNodes()
            selectedNodeSelection = refreshedNodeSelector.selectedNode()
        }
        selectedRow = NodeRowSelection.of(selectedNodeSelection)
    }

    // pre-fill custom fields if a custom node was previously saved
    LaunchedEffect(showCustomFields, selectedNodeSelection) {
        if (showCustomFields && customUrl.isEmpty()) {
            val savedNode = selectedNodeSelection
            if (savedNode is NodeSelection.Custom) {
                val node = savedNode.toNode()
                if (node.apiType == customApiType) {
                    customUrl = node.url
                    customNodeName = node.name
                }
            }
        }
    }

    // one selection is checked at a time, as the iOS loading popup enforces, so a slow check
    // finishing late can't replace a node picked after it. Each selection claims isLoading before
    // launching, so a second tap in the same frame is already turned away
    fun selectPresetNode(nodeName: String) {
        if (isLoading) return

        val row = NodeRowSelection.Preset(nodeName)
        if (selectedRow == row && NodeRowSelection.of(selectedNodeSelection) == row) {
            return
        }

        selectedRow = row
        customUrl = ""
        customNodeName = ""

        isLoading = true
        scope.launch {
            try {
                val node =
                    withContext(Dispatchers.IO) {
                        nodeSelector.selectPresetNode(nodeName)
                    }

                withContext(Dispatchers.IO) {
                    nodeSelector.checkSelectedNode(node)
                }
                refreshNodeState()

                // launch snackbar in separate coroutine so it doesn't block finally
                scope.launch {
                    // a clearnet node leaves Tor on, so the confirmation says how Cove reached it
                    val message =
                        if (nodeSelector.connectsThroughTor(node)) successConnectedThroughTor else successConnected
                    snackbarHostState.showSnackbar(message.format(node.url))
                }
            } catch (e: NodeSelectorException.NodeNotFound) {
                Log.e("NodeSettingsScreen", "Node not found", e)
                errorTitle = errorTitleDefault
                errorMessage = errorNotFound
                showErrorDialog = true
            } catch (e: NodeSelectorException.NodeAccessException) {
                // checkSelectedNode returns the failure without logging it, unlike checkAndSaveNode
                Log.w(TAG, "Preset node check failed for $nodeName: ${e.v1}")
                errorTitle = errorConnectionFailed
                errorMessage = errorConnectionMessage
                showErrorDialog = true
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e(TAG, "Preset node selection failed for $nodeName", e)
                errorTitle = errorTitleDefault
                errorMessage = errorUnknown
                showErrorDialog = true
            } finally {
                isLoading = false
            }
        }
    }

    // a found server already proved it serves this network, and picking it runs the same check
    // and save as a custom node
    fun selectDiscoveredNode(found: DiscoveredNode) {
        if (isLoading) return

        isLoading = true
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    nodeSelector.checkAndSaveNode(found.node)
                }

                refreshNodeState()

                // a picked server is saved as a custom node, which the custom form shows
                customUrl = found.node.url
                customNodeName = found.node.name

                scope.launch {
                    val message = if (nodeSelector.connectsThroughTor(found.node)) successSavedTorOn else successSaved
                    snackbarHostState.showSnackbar(message)
                }
            } catch (_: NodeSelectorException.SelectionSuperseded) {
                refreshNodeState()
            } catch (_: NodeSelectorException.NodeAccessException) {
                errorTitle = errorConnectionFailed
                errorMessage = errorConnectionMessage
                showErrorDialog = true
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e(TAG, "Saving a discovered node failed", e)
                errorTitle = errorTitleDefault
                errorMessage = errorUnknown
                showErrorDialog = true
            } finally {
                isLoading = false
            }
        }
    }

    // checks and saves a custom node with `save`, offering to trust a certificate Cove can't verify
    suspend fun saveCustomNode(
        node: Node,
        turnsOnTor: Boolean,
        save: suspend () -> Unit,
    ) {
        try {
            withContext(Dispatchers.IO) { save() }
            refreshNodeState()

            // launch snackbar in separate coroutine so it doesn't block finally
            scope.launch {
                val message =
                    when {
                        turnsOnTor -> successSavedThroughTor
                        nodeSelector.connectsThroughTor(node) -> successSavedTorOn
                        else -> successSaved
                    }
                snackbarHostState.showSnackbar(message)
            }
        } catch (_: NodeSelectorException.SelectionSuperseded) {
            refreshNodeState()
        } catch (e: NodeSelectorException.CertificateNotTrusted) {
            untrustedCertificate = UntrustedCertificate(node, e.fingerprint)
        } catch (e: NodeSelectorException.CertificateChanged) {
            Log.w(TAG, "Custom node presented a different certificate than the pinned one", e)
            errorTitle = certificateChangedTitle
            errorMessage = certificateChangedMessage
            showErrorDialog = true
        } catch (e: NodeSelectorException.ReadCertificateException) {
            errorTitle = errorConnectionFailed
            errorMessage = errorCertificateRead.format(e.v1)
            showErrorDialog = true
        } catch (_: NodeSelectorException.NodeAccessException) {
            // the exception can include credentials from the URL
            Log.e(TAG, "Unable to connect to custom node")
            errorTitle = errorConnectionFailed
            errorMessage = errorConnectionMessage
            showErrorDialog = true
        } catch (e: NodeSelectorException.TorUnavailable) {
            errorTitle = errorTorTitle
            errorMessage = e.v1
            showErrorDialog = true
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            Log.e(TAG, "Unable to save custom node")
            errorTitle = errorTitleDefault
            errorMessage = errorUnknown
            showErrorDialog = true
        }
    }

    // the form's node, or null after showing why its url doesn't parse
    suspend fun parseCustomNode(apiType: ApiType): Node? =
        try {
            withContext(Dispatchers.IO) {
                nodeSelector.parseCustomNode(customUrl, apiType, customNodeName)
            }
        } catch (_: NodeSelectorException.ParseNodeUrlException) {
            Log.e(TAG, "Unable to parse node URL")
            errorTitle = errorParseTitle
            errorMessage = errorParseMessage
            showErrorDialog = true
            null
        }

    fun checkAndSaveCustomNode() {
        // nothing to save without a custom row, or while another selection is being checked
        val apiType = customApiType?.takeUnless { isLoading } ?: return

        if (customUrl.isEmpty()) {
            errorTitle = errorTitleDefault
            errorMessage = errorUrlEmpty
            showErrorDialog = true
            return
        }

        val turnsOnTor = customNodeSave == CustomNodeSave.TURN_ON_TOR

        isLoading = true
        isTurningOnTor = turnsOnTor
        scope.launch {
            try {
                val node = parseCustomNode(apiType) ?: return@launch

                // update fields with parsed values
                customUrl = node.url
                customNodeName = node.name

                saveCustomNode(node, turnsOnTor) { nodeSelector.checkAndSaveNode(node) }
            } finally {
                isLoading = false
                isTurningOnTor = false
            }
        }
    }

    // the user compared the fingerprint with their server's and chose to trust it
    fun trustCertificate(untrusted: UntrustedCertificate) {
        untrustedCertificate = null
        if (isLoading) return

        val node = untrusted.node
        val turnsOnTor = nodeSelector.customNodeSave(node.url, node.apiType) == CustomNodeSave.TURN_ON_TOR

        isLoading = true
        isTurningOnTor = turnsOnTor
        scope.launch {
            try {
                saveCustomNode(node, turnsOnTor) {
                    nodeSelector.trustCertificateAndSaveNode(node, untrusted.fingerprint)
                }
            } finally {
                isLoading = false
                isTurningOnTor = false
            }
        }
    }

    Scaffold(
        modifier =
            modifier
                .fillMaxSize()
                .padding(WindowInsets.safeDrawing.asPaddingValues()),
        snackbarHost = { SnackbarHost(snackbarHostState) },
        topBar = @Composable {
            SettingsTopAppBar(
                title = stringResource(R.string.title_settings_node),
                onBack = { app.popRoute() },
                modifier = Modifier.height(56.dp),
                actions = {
                    if (isLoading) {
                        Box(
                            modifier = Modifier.padding(end = 16.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.width(24.dp).height(24.dp),
                            )
                        }
                    }
                },
            )
        },
        content = { paddingValues ->
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .verticalScroll(rememberScrollState())
                        .padding(paddingValues),
            ) {
                SectionHeader(stringResource(R.string.title_settings_node), showDivider = false)
                MaterialSection {
                    Column {
                        // preset nodes
                        presetNodes.forEachIndexed { index, node ->
                            NodeRow(
                                nodeName = node.name,
                                enabled = !isLoading,
                                isSelected = selectedRow == NodeRowSelection.Preset(node.name),
                                onClick = { selectPresetNode(node.name) },
                            )

                            if (index < presetNodes.size - 1) {
                                MaterialDivider()
                            }
                        }

                        // add divider before custom options
                        if (presetNodes.isNotEmpty()) {
                            MaterialDivider()
                        }

                        // custom electrum
                        NodeRow(
                            nodeName = customElectrum,
                            enabled = !isLoading,
                            isSelected = selectedRow == customElectrumRow,
                            onClick = { selectedRow = customElectrumRow },
                        )

                        MaterialDivider()

                        // custom esplora
                        NodeRow(
                            nodeName = customEsplora,
                            enabled = !isLoading,
                            isSelected = selectedRow == customEsploraRow,
                            onClick = { selectedRow = customEsploraRow },
                        )
                    }
                }

                Spacer(modifier = Modifier.height(MaterialSpacing.medium))
                SectionHeader(stringResource(R.string.node_lan_section))
                LanNodesSection(
                    search = discovery.state,
                    selectedUrl = (selectedNodeSelection as? NodeSelection.Custom)?.v1?.url,
                    onSearch = { discovery.start() },
                    onStop = { discovery.stop() },
                    onSelect = { selectDiscoveredNode(it) },
                )

                // custom node input fields
                if (showCustomFields) {
                    Spacer(modifier = Modifier.height(MaterialSpacing.medium))

                    SectionHeader(stringResource(R.string.settings_node_custom_section))
                    MaterialSection {
                        Column(
                            modifier =
                                Modifier
                                    .fillMaxWidth()
                                    .padding(MaterialSpacing.medium),
                            verticalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            OutlinedTextField(
                                value = customUrl,
                                enabled = !isLoading,
                                onValueChange = { customUrl = it },
                                label = { Text(stringResource(R.string.node_url_label)) },
                                placeholder = { Text(stringResource(R.string.node_url_placeholder)) },
                                keyboardOptions =
                                    KeyboardOptions(
                                        keyboardType = KeyboardType.Uri,
                                        capitalization = KeyboardCapitalization.None,
                                    ),
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )

                            OutlinedTextField(
                                value = customNodeName,
                                enabled = !isLoading,
                                onValueChange = { customNodeName = it },
                                label = { Text(stringResource(R.string.node_name_label)) },
                                placeholder = { Text(stringResource(R.string.node_name_placeholder)) },
                                keyboardOptions =
                                    KeyboardOptions(
                                        capitalization = KeyboardCapitalization.None,
                                    ),
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )

                            Button(
                                onClick = { checkAndSaveCustomNode() },
                                enabled = customUrl.isNotEmpty() && !isLoading,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                val saveTitle =
                                    when (customNodeSave) {
                                        CustomNodeSave.SAVE -> R.string.node_save_button
                                        CustomNodeSave.TURN_ON_TOR -> R.string.node_connect_through_tor_button
                                    }
                                Text(stringResource(saveTitle))
                            }

                            when {
                                isTurningOnTor ->
                                    Text(
                                        text = stringResource(R.string.node_turning_on_tor),
                                        style = MaterialTheme.typography.bodySmall,
                                    )

                                customNodeSave == CustomNodeSave.TURN_ON_TOR ->
                                    Column {
                                        Text(
                                            text = stringResource(R.string.node_tor_note),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                        TextButton(
                                            onClick = ::openTorProxy,
                                            modifier = Modifier.testTag("node.tor.proxyLink"),
                                        ) {
                                            Text(stringResource(R.string.node_tor_proxy_link))
                                        }
                                    }
                            }
                        }
                    }
                }

                Spacer(modifier = Modifier.height(MaterialSpacing.medium))
                NodeTorSection(mode = torMode, nodeConnectsDirectly = nodeConnectsDirectly, onOpenTor = ::openTor)
            }
        },
    )

    untrustedCertificate?.let { untrusted ->
        AlertDialog(
            onDismissRequest = { untrustedCertificate = null },
            title = { Text(stringResource(R.string.node_certificate_title)) },
            text = {
                Column(
                    modifier = Modifier.verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(MaterialSpacing.small),
                ) {
                    Text(stringResource(R.string.node_certificate_message, untrusted.node.url))
                    Text(
                        text = untrusted.fingerprint,
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                        modifier = Modifier.testTag("node.certificate.fingerprint"),
                    )
                }
            },
            confirmButton = {
                TextButton(onClick = { trustCertificate(untrusted) }) {
                    Text(stringResource(R.string.node_certificate_trust))
                }
            },
            dismissButton = {
                TextButton(onClick = { untrustedCertificate = null }) {
                    Text(stringResource(R.string.btn_cancel))
                }
            },
        )
    }

    if (showErrorDialog) {
        AlertDialog(
            onDismissRequest = { showErrorDialog = false },
            title = { Text(errorTitle) },
            text = { Text(errorMessage) },
            confirmButton = {
                TextButton(onClick = { showErrorDialog = false }) {
                    Text(stringResource(R.string.btn_ok))
                }
            },
        )
    }
}

@Composable
private fun LanNodesSection(
    search: NodeDiscoveryState,
    selectedUrl: String?,
    onSearch: () -> Unit,
    onStop: () -> Unit,
    onSelect: (DiscoveredNode) -> Unit,
) {
    val isSearching = search is NodeDiscoveryState.Searching
    val found =
        when (search) {
            is NodeDiscoveryState.Searching -> search.found
            is NodeDiscoveryState.Stopped -> search.found
            is NodeDiscoveryState.Finished -> search.found
            NodeDiscoveryState.Idle, is NodeDiscoveryState.Failed -> emptyList()
        }

    MaterialSection {
        Column {
            found.forEach { server ->
                DiscoveredNodeRow(
                    found = server,
                    isSelected = server.node.url == selectedUrl,
                    onClick = { onSelect(server) },
                )

                MaterialDivider()
            }

            if (search is NodeDiscoveryState.Finished && search.found.isEmpty()) {
                LanSearchEmptyState()
                MaterialDivider()
            }

            lanSearchMessage(search)?.let {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    if (isSearching) {
                        CircularProgressIndicator(modifier = Modifier.width(16.dp).height(16.dp), strokeWidth = 2.dp)
                    }

                    Text(
                        text = it,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                MaterialDivider()
            }

            // a running search can be stopped, keeping the servers it found
            val searchLabel =
                when (search) {
                    NodeDiscoveryState.Idle -> R.string.node_lan_find
                    is NodeDiscoveryState.Searching -> R.string.node_lan_stop
                    else -> R.string.node_lan_search_again
                }

            TextButton(
                onClick = if (isSearching) onStop else onSearch,
                modifier = Modifier.fillMaxWidth().padding(horizontal = 4.dp),
            ) {
                Text(
                    text = stringResource(searchLabel),
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
    }
}

/**
 * Shown when a search finds nothing
 *
 * Android asks for no Local Network access, so the likeliest cause is the node being on another
 * network
 */
@Composable
private fun LanSearchEmptyState() {
    MaterialSettingsItem(
        title = stringResource(R.string.node_lan_none_found),
        subtitle = stringResource(R.string.node_lan_none_found_hint),
        icon = Icons.Default.SearchOff,
        iconTint = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

/** What to tell the person about the search, or nothing when its servers say it all */
@Composable
private fun lanSearchMessage(search: NodeDiscoveryState): String? =
    when (search) {
        NodeDiscoveryState.Idle, is NodeDiscoveryState.Stopped -> null
        is NodeDiscoveryState.Searching -> stringResource(R.string.node_lan_searching)

        // an empty search shows LanSearchEmptyState instead
        is NodeDiscoveryState.Finished -> null
        is NodeDiscoveryState.Failed ->
            when (search.error) {
                is NodeDiscoveryException.NoLocalNetwork -> stringResource(R.string.node_lan_no_network)
                is NodeDiscoveryException.LocalNetworkBlocked -> stringResource(R.string.node_lan_blocked)
            }
    }

@Composable
private fun DiscoveredNodeRow(
    found: DiscoveredNode,
    isSelected: Boolean,
    onClick: () -> Unit,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(horizontal = 16.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = found.host,
                style = MaterialTheme.typography.bodyMedium,
            )

            val detail =
                found.software?.let { stringResource(R.string.node_lan_detail, it, found.address) } ?: found.address

            Text(
                text = detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        if (isSelected) {
            Icon(
                imageVector = Icons.Default.Check,
                contentDescription = stringResource(R.string.content_description_selected),
                tint = MaterialTheme.colorScheme.primary,
            )
        }
    }
}

/**
 * The row selected on the node screen
 *
 * Kept apart from the saved node's name, which the person chooses, so a custom node named like a
 * preset or like a custom row still selects its own row and re-saves with its own api
 */
private sealed interface NodeRowSelection {
    data class Preset(
        val name: String,
    ) : NodeRowSelection

    data class Custom(
        val apiType: ApiType,
    ) : NodeRowSelection

    companion object {
        // a saved custom node selects the custom row for its api, which shows it in the form
        fun of(selection: NodeSelection): NodeRowSelection =
            when (selection) {
                is NodeSelection.Preset -> Preset(selection.v1.name)
                is NodeSelection.Custom -> Custom(selection.v1.apiType)
            }

        private const val PRESET_PREFIX = "preset:"
        private const val CUSTOM_PREFIX = "custom:"

        val Saver: Saver<NodeRowSelection, String> =
            Saver(
                save = { row ->
                    when (row) {
                        is Preset -> PRESET_PREFIX + row.name
                        is Custom -> CUSTOM_PREFIX + row.apiType.name
                    }
                },
                restore = { saved ->
                    when {
                        saved.startsWith(PRESET_PREFIX) -> Preset(saved.removePrefix(PRESET_PREFIX))
                        else -> Custom(ApiType.valueOf(saved.removePrefix(CUSTOM_PREFIX)))
                    }
                },
            )
    }
}

/**
 * How Cove's connections leave the device: a quiet link to Tor while it's off, and the Tor mode
 * while it's on, saying when the node itself connects directly
 */
@Composable
private fun NodeTorSection(
    mode: TorMode?,
    nodeConnectsDirectly: Boolean,
    onOpenTor: () -> Unit,
) {
    if (mode is TorMode.Off) {
        TextButton(
            onClick = onOpenTor,
            modifier = Modifier.padding(horizontal = MaterialSpacing.small).testTag("node.tor.link"),
        ) {
            Text(stringResource(R.string.node_tor_link))
        }
        return
    }

    MaterialSection {
        MaterialSettingsItem(
            title = stringResource(R.string.title_settings_tor),
            subtitle = torModeRowValue(mode),
            icon = Icons.Default.VpnLock,
            onClick = onOpenTor,
            modifier = Modifier.testTag("node.tor"),
        )
    }
    val footer = if (nodeConnectsDirectly) R.string.node_tor_footer_local else R.string.node_tor_footer
    Text(
        text = stringResource(footer),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier =
            Modifier
                .padding(horizontal = MaterialSpacing.medium, vertical = MaterialSpacing.small)
                .testTag("node.tor.footer"),
    )
}

@Composable
private fun NodeRow(
    nodeName: String,
    enabled: Boolean,
    isSelected: Boolean,
    onClick: () -> Unit,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .clickable(enabled = enabled, onClick = onClick)
                .padding(horizontal = 16.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = nodeName,
            style = MaterialTheme.typography.bodyMedium,
        )

        if (isSelected) {
            Icon(
                imageVector = Icons.Default.Check,
                contentDescription = stringResource(R.string.content_description_selected),
                tint = MaterialTheme.colorScheme.primary,
            )
        }
    }
}
