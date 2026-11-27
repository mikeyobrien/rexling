package dev.shulhi.rex

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** First run: the address is the only thing needed. The name comes from the host; the rest waits behind [onMore]. */
@Composable internal fun EmptyServerContent(onConnect: (String)->String?,onMore: (String)->Unit) {
    val scheme=MaterialTheme.colorScheme
    var address by rememberSaveable {mutableStateOf("")}
    var error by remember {mutableStateOf<String?>(null)}
    fun connect() {if(address.isNotBlank()) error=onConnect(ServerProfile.completeAddress(address))}
    Column(Modifier.fillMaxWidth().padding(16.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
        Text("Connect to Rex",Modifier.padding(start=4.dp,top=4.dp),style=SettingsType.title)
        BasicTextField(address,{address=it;error=null},Modifier.fillMaxWidth().height(52.dp).clip(RoundedCornerShape(16.dp)).border(1.dp,scheme.primary.copy(alpha=.6f),RoundedCornerShape(16.dp))
            .padding(horizontal=16.dp).semantics {contentDescription="Server address"},
            textStyle=TextStyle(fontFamily=MonoUi,fontSize=15.sp,color=scheme.onSurface),singleLine=true,cursorBrush=SolidColor(scheme.primary),
            keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Uri,imeAction=ImeAction.Go,autoCorrectEnabled=false),keyboardActions=KeyboardActions(onGo={connect()}),
            decorationBox={field->Row(Modifier.fillMaxHeight(),verticalAlignment=Alignment.CenterVertically,horizontalArrangement=Arrangement.spacedBy(12.dp)) {
                ServerGlyph(ServerIcon.GLOBE,Modifier.size(18.dp))
                Box(Modifier.weight(1f)) {if(address.isEmpty()) Text("rex.example.ts.net",fontFamily=MonoUi,fontSize=15.sp,color=scheme.onSurfaceVariant.copy(alpha=.6f));field()}
            }})
        error?.let {Text(it,Modifier.padding(horizontal=4.dp),style=SettingsType.detail,color=scheme.error)}
        KitButton("Connect",::connect,Modifier.fillMaxWidth(),KitTone.PRIMARY,enabled=address.isNotBlank())
        Row(Modifier.fillMaxWidth().heightIn(min=44.dp).clip(Kit.row).clickable(role=androidx.compose.ui.semantics.Role.Button) {onMore(ServerProfile.completeAddress(address))}.padding(horizontal=6.dp),
            verticalAlignment=Alignment.CenterVertically) {
            Text("Name, icon, network",Modifier.weight(1f),style=SettingsType.body,color=scheme.onSurfaceVariant)
            ChromeSymbol(ChromeIcon.CHEVRON,Modifier.size(16.dp),scheme.onSurfaceVariant)
        }
    }
}

@Composable internal fun ServersSheet(model: RexModel,hazeState: dev.chrisbanes.haze.HazeState?=null,onDismiss: ()->Unit) {
    var editing by remember {mutableStateOf<ServerProfile?>(null)}
    var editor by remember {mutableStateOf(false)}
    SheetCard("Servers","Close servers",onDismiss,hazeState,actions={KitRoundButton(ChromeIcon.ADD,"Add server") {editing=null;editor=true}}) {
        Column(Modifier.fillMaxWidth().heightIn(max=sheetBodyMax(560.dp)).verticalScroll(rememberScrollState()).padding(horizontal=16.dp).padding(bottom=12.dp)) {
            if(model.servers.isEmpty()) Text("Add a Rex server to get started.",Modifier.padding(vertical=16.dp))
            for(server in model.servers) {
                val selected=server.id==model.activeServerId
                val status=model.serverStatuses[server.id] ?: ServerStatus()
                var menu by remember(server.id) {mutableStateOf(false)}
                Row(Modifier.fillMaxWidth().padding(bottom=4.dp).heightIn(min=56.dp).clip(Kit.row)
                    .background(if(selected) MaterialTheme.colorScheme.primaryContainer.copy(alpha=.65f) else Kit.groupFill())
                    .clickable {onDismiss();model.connectServer(server.id)}.padding(start=12.dp,top=8.dp,bottom=8.dp),verticalAlignment=Alignment.CenterVertically) {
                    Box(Modifier.size(7.dp).background(if(status.connected) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.outline,RoundedCornerShape(4.dp)))
                    Spacer(Modifier.width(11.dp))
                    ServerGlyph(server.icon,Modifier.size(22.dp))
                    Spacer(Modifier.width(10.dp))
                    Column(Modifier.weight(1f)) {
                        Text(server.label,style=SettingsType.row,maxLines=1,overflow=TextOverflow.Ellipsis)
                        Text(server.endpoint,style=SettingsType.detail,color=MaterialTheme.colorScheme.onSurfaceVariant,maxLines=1,overflow=TextOverflow.Ellipsis)
                        Text(when(status.phase) {
                            "connected"->if(selected) "Connected · viewing" else "Connected"
                            "connecting"->"Connecting…";"reconnecting"->"Reconnecting…";"paused"->"Paused"
                            "error"->"Connection failed";else->"Disconnected"
                        },style=SettingsType.detail,color=if(status.connected) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant)
                        if(status.error.isNotBlank()) Text(status.error,style=SettingsType.detail,maxLines=2,overflow=TextOverflow.Ellipsis,color=MaterialTheme.colorScheme.error)
                    }
                    Box {
                        ChromeButton(ChromeIcon.MORE,"Server actions for ${server.label}") {menu=true}
                        DropdownMenu(menu,{menu=false},containerColor=MaterialTheme.colorScheme.surface,tonalElevation=0.dp,shape=Kit.group) {
                            TerminalMenuItem("Edit",ChromeIcon.EDIT,onClick={menu=false;editing=server;editor=true})
                            if(status.maintained) TerminalMenuItem("Disconnect",ChromeIcon.UNPLUG,onClick={menu=false;model.disconnectServer(server.id)})
                            TerminalMenuItem("Forget server",ChromeIcon.DELETE,onClick={menu=false;model.forgetServer(server.id)})
                        }
                    }
                }
            }
        }
    }
    if(editor) ServerEditor(editing,onClose={editor=false},status=model.serverStatuses[editing?.id] ?: ServerStatus(),onSave={label,endpoint,icon->model.saveServer(editing?.id,label,endpoint,icon)})
}

@Composable internal fun ServerEditor(server: ServerProfile?,onClose: ()->Unit,status: ServerStatus=ServerStatus(),initialEndpoint: String="",onSave: (String,String,ServerIcon)->String?) {
    val networkStatus by NetworkSettings.status.collectAsState()
    val tailnetConnected=networkStatus.optJSONObject("tailscale")?.optString("BackendState")=="Running"
    val savedRoute=remember(server?.endpoint) {NetworkSettings.route(server?.endpoint.orEmpty())}
    val savedKey=remember(server?.endpoint) {NetworkSettings.selectedKey(server?.endpoint.orEmpty())}
    var name by remember(server?.id) {mutableStateOf(server?.label.orEmpty())}
    var endpoint by remember(server?.id) {mutableStateOf(server?.endpoint ?: initialEndpoint)}
    var icon by remember(server?.id) {mutableStateOf(server?.icon ?: ServerIcon.GLOBE)}
    var error by remember {mutableStateOf<String?>(null)}
    var route by remember(server?.id) {mutableStateOf(NetworkSettings.route(server?.endpoint ?: initialEndpoint))}
    var selectedKey by remember(server?.id) {mutableStateOf(savedKey)}
    var routesOpen by remember {mutableStateOf(false)}
    var networkOpen by remember {mutableStateOf(false)}
    var busy by remember {mutableStateOf(false)}
    val scope=rememberCoroutineScope()
    val normalized=remember(endpoint) {runCatching {ServerProfile.normalizeEndpoint(endpoint)}.getOrNull()}
    val ssh=normalized?.startsWith("ssh://")==true
    val reachable=status.connected && normalized!=null && normalized==server?.endpoint &&
        route==savedRoute && (!ssh || selectedKey==savedKey)
    val checkAllowed=normalized!=null && !busy && !networkOpen
    val checkingKey=selectedKey.takeIf {ssh}
    var urlCheck by remember(normalized,route,checkingKey,checkAllowed,tailnetConnected) {
        mutableStateOf<ServerUrlCheck>(ServerUrlCheck.Editing)
    }
    LaunchedEffect(normalized,route,checkingKey,checkAllowed,tailnetConnected,reachable) {
        if(normalized==null || !checkAllowed || reachable) return@LaunchedEffect
        urlCheck=ServerUrlCheck.Editing
        delay(700)
        if(route==ServerNetworkRoute.BUILTIN && !tailnetConnected) {
            urlCheck=ServerUrlCheck.Error("Connect to built-in Tailscale first")
        } else {
            urlCheck=ServerUrlCheck.Checking
            urlCheck=NetworkSettings.checkServer(normalized,route,checkingKey)
        }
    }
    val urlState=if(reachable) ServerUrlCheck.Reachable(status.version) else urlCheck
    // Opened from a dialog, so it has to rise above it rather than dock beneath.
    if(networkOpen) CompositionLocalProvider(LocalSheetDock provides null) {NetworkSheet(onClose={networkOpen=false})}
    KitDialog(onDismissRequest={if(!busy) onClose()},title={Text(if(server==null) "Add server" else "Edit server",style=SettingsType.title)},text={
        Column(Modifier.verticalScroll(rememberScrollState()),verticalArrangement=Arrangement.spacedBy(10.dp)) {
            Row(Modifier.fillMaxWidth(),horizontalArrangement=Arrangement.spacedBy(10.dp),verticalAlignment=Alignment.CenterVertically) {
                ServerIconPicker(icon,compact=true,enabled=!busy) {icon=it}
                OutlinedTextField(name,{name=it;error=null},Modifier.weight(1f),label={Text("Name")},singleLine=true,enabled=!busy,textStyle=SettingsType.body)
            }
            OutlinedTextField(endpoint,{endpoint=it;error=null},Modifier.fillMaxWidth(),label={Text("Server URL")},singleLine=true,enabled=!busy,
                isError=urlState is ServerUrlCheck.Error,textStyle=SettingsType.body,
                keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Uri),placeholder={Text("https://host.tailnet.ts.net",fontSize=11.sp)},
                supportingText={ServerUrlStatus(urlState)})
            if(normalized!=null) Column(Modifier.fillMaxWidth().clip(Kit.row).background(MaterialTheme.colorScheme.surfaceVariant.copy(alpha=.5f)).padding(12.dp)) {
                Text("Connection network",style=SettingsType.detail,color=MaterialTheme.colorScheme.onSurfaceVariant)
                Box {
                    TextButton(enabled=!busy,onClick={routesOpen=true},contentPadding=PaddingValues(horizontal=0.dp,vertical=4.dp)) {Text(route.label,style=SettingsType.row);Text(" ▾")}
                    DropdownMenu(expanded=routesOpen,onDismissRequest={routesOpen=false}) {
                        ServerNetworkRoute.entries.forEach {choice->DropdownMenuItem(text={Text(choice.label,style=SettingsType.row)},onClick={route=choice;routesOpen=false})}
                    }
                }
                if(route==ServerNetworkRoute.BUILTIN) {
                    Text("Use a tailnet IP or device name. No Tailscale VPN app required.",style=SettingsType.detail,color=MaterialTheme.colorScheme.onSurfaceVariant)
                    TextButton(onClick={networkOpen=true},contentPadding=PaddingValues(horizontal=0.dp,vertical=4.dp)) {Text(if(tailnetConnected) "Connected" else "Set up / sign in",style=SettingsType.detail)}
                } else Text("Use this phone’s network and existing VPN.",style=SettingsType.detail,color=MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if(ssh) SshKeyEditor(selectedKey,enabled=!busy) {selectedKey=it}
            error?.let {Text(it,color=MaterialTheme.colorScheme.error,fontSize=12.sp)}
        }
    },confirmButton={Button(onClick={
        val profile=runCatching {ServerProfile.create(name,endpoint,icon=icon)}.getOrElse {error=it.message;return@Button}
        val requestedRoute=route
        val requestedKey=selectedKey
        busy=true
        scope.launch {
            val previous=NetworkSettings.route(profile.endpoint)
            val previousKey=NetworkSettings.selectedKey(profile.endpoint)
            val isSsh=profile.endpoint.startsWith("ssh://")
            var committed=false
            try {
                error=NetworkSettings.saveRoute(profile.endpoint,requestedRoute) ?:
                    (if(isSsh) NetworkSettings.assignKey(profile.endpoint,requestedKey) else null) ?:
                    onSave(profile.label,profile.endpoint,profile.icon)
                committed=error==null
            } catch(cancelled: kotlinx.coroutines.CancellationException) {
                throw cancelled
            } catch(failure: Exception) {
                error=failure.message ?: "Could not save server"
            } finally {
                if(!committed) kotlinx.coroutines.withContext(kotlinx.coroutines.NonCancellable) {
                    if(previous!=requestedRoute) NetworkSettings.saveRoute(profile.endpoint,previous)
                    if(isSsh && previousKey!=requestedKey) NetworkSettings.assignKey(profile.endpoint,previousKey)
                }
                busy=false
            }
            if(committed) onClose()
        }
    },enabled=endpoint.isNotBlank() && !busy) {Text(if(busy) "Saving…" else if(server==null) "Save & connect" else "Save")}},
        dismissButton={TextButton(enabled=!busy,onClick=onClose) {Text("Cancel")}})
}

@Composable private fun ServerUrlStatus(status: ServerUrlCheck) {
    val colors=MaterialTheme.colorScheme
    val green=if(LocalTerminalPalette.current.dark) Color(0xff73cd87) else Color(0xff217638)
    when(status) {
        ServerUrlCheck.Editing -> Text("HTTPS address or ssh://user@host",style=SettingsType.detail)
        else -> Row(Modifier.padding(top=4.dp),verticalAlignment=Alignment.CenterVertically,horizontalArrangement=Arrangement.spacedBy(6.dp)) {
            when(status) {
                ServerUrlCheck.Checking -> {
                    CircularProgressIndicator(Modifier.size(14.dp),strokeWidth=1.5.dp,color=colors.onSurfaceVariant)
                    Text("Checking…",style=SettingsType.detail,color=colors.onSurfaceVariant)
                }
                is ServerUrlCheck.Reachable -> {
                    Box(Modifier.size(16.dp).border(1.dp,green,CircleShape),contentAlignment=Alignment.Center) {
                        ChromeSymbol(ChromeIcon.CHECK,Modifier.size(10.dp),green)
                    }
                    Text(buildAnnotatedString {
                        withStyle(SpanStyle(color=green)) {append("Reachable")}
                        if(status.version.isNotBlank()) withStyle(SpanStyle(color=colors.onSurfaceVariant)) {
                            append(" · Rex ${status.version}")
                        }
                    },style=SettingsType.detail)
                }
                is ServerUrlCheck.Error -> {
                    Box(Modifier.size(14.dp).border(1.dp,colors.error,CircleShape),contentAlignment=Alignment.Center) {
                        Text("!",style=SettingsType.paneDetail,color=colors.error)
                    }
                    Text("Can’t reach server · ${status.reason}",style=SettingsType.detail,color=colors.error)
                }
                ServerUrlCheck.Editing -> Unit
            }
        }
    }
}

private enum class ServerConfirmation(val label: String) { DISCONNECT("Disconnect"), REMOVE("Remove") }

@Composable private fun ServerConfirmationDialog(
    server: ServerProfile,action: ServerConfirmation,onCancel: ()->Unit,onConfirm: ()->Unit,
) {
    AlertDialog(onDismissRequest=onCancel,title={Text("${action.label} server?")},
        text={Text(when(action) {
            ServerConfirmation.DISCONNECT -> "Disconnect from “${server.label}” on this phone?"
            ServerConfirmation.REMOVE -> "Remove “${server.label}” from this phone?"
        })},
        confirmButton={TextButton(onClick=onConfirm) {
            Text(action.label,color=if(action==ServerConfirmation.REMOVE) MaterialTheme.colorScheme.error else LocalContentColor.current)
        }},
        dismissButton={TextButton(onClick=onCancel) {Text("Cancel")}})
}
