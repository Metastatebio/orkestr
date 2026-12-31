"""Deep-only native correlation; no Root, real credentials or business actions."""
import copy
from pathlib import Path
import unittest
from protocol import Channel,PROTOCOL,Refused
from desk_tool import advertisement,validate_call,validate_submission
from test_protocol import IDENTITY,request,turn


def active():
    channel=Channel(Path('/synthetic/workspace'),desk_login=True)
    identity={**IDENTITY,'role':'deep'}
    channel.client({'id':1,'method':'OpenOwnedSession','params':{'protocol':PROTOCOL,'identity':identity}})
    channel.stage='ready';channel.native='synthetic-native'
    request(channel,turn(),'CommitExecution',6)
    channel.provider({'id':4,'result':{'turn':{'id':'synthetic-turn','status':'inProgress'}}})
    return channel


def call():
    return {'id':0,'method':'item/tool/call','params':{'tool':'orkestr_desk_login','callId':'call:1',
        'threadId':'synthetic-native','turnId':'synthetic-turn','arguments':{'operation_id':'synthetic-login'}}}


class DeskToolTests(unittest.TestCase):
    def test_only_deep_fixed_profile_accepts_and_burns_one_exact_native_call(self):
        channel=active();output=channel.provider(call())
        self.assertEqual(output['params']['frame']['params']['arguments'],{'operation_id':'synthetic-login'})
        with self.assertRaises(Refused):channel.provider(call())
        for role in ('fast','worker'):
            channel=Channel(Path('/synthetic/workspace'),desk_login=True)
            with self.assertRaises(Refused):channel.client({'id':1,'method':'OpenOwnedSession','params':{
                'protocol':PROTOCOL,'identity':{**IDENTITY,'role':role}}})

    def test_no_caller_role_conversation_command_environment_or_path(self):
        for field,value in [('role','deep'),('conversation','synthetic'),('command','/bin/sh'),('environment',{}),('path','/other')]:
            value_call=call();value_call['params']['arguments'][field]=value
            with self.assertRaises(Refused):validate_call(value_call,'synthetic-native','synthetic-turn')
        value=call();value['params']['threadId']='other-native'
        with self.assertRaises(Refused):validate_call(value,'synthetic-native','synthetic-turn')
        value=call();value['params']['turnId']='other-turn'
        with self.assertRaises(Refused):validate_call(value,'synthetic-native','synthetic-turn')

    def test_result_format_offered_by_codex_0_180_is_checked_and_never_forwarded(self):
        expected=validate_call(call(),'synthetic-native','synthetic-turn')
        for value in ('structuredContent',None):
            frame=call();frame['params'].update(namespace=None,supportedResultFormat=value)
            self.assertEqual(validate_call(frame,'synthetic-native','synthetic-turn'),expected)
        for value in ('other',True,['structuredContent'],{}):
            frame=call();frame['params']['supportedResultFormat']=value
            with self.assertRaises(Refused):validate_call(frame,'synthetic-native','synthetic-turn')

    def test_native_request_id_boundary(self):
        for value in (0,1,2**53-1,'synthetic-id','\u00e9'*64):
            frame=call();frame['id']=value
            self.assertEqual(validate_call(frame,'synthetic-native','synthetic-turn')['id'],value)
        for value in (True,False,-1,2**53,1.0,None,'','\u00e9'*65,
                      'line\nfeed','nul\0byte','delete\x7f','next\x85line'):
            frame=call();frame['id']=value
            with self.assertRaises(Refused):validate_call(frame,'synthetic-native','synthetic-turn')

    def test_result_keeps_the_native_request_and_refuses_anything_else(self):
        native={'id':'native-request','result':{'contentItems':[{'type':'inputText','text':'bounded'}],'success':True}}
        outer={'id':11,'method':'ToolResult','params':{'owned_handle':'synthetic-owned','frame':native}}
        clean=validate_submission(outer,'synthetic-owned','native-request')
        self.assertEqual((clean['id'],clean['params']['frame']['id']),(11,'native-request'))
        native['result']['contentItems'][0]['text']='changed'
        self.assertEqual(clean['params']['frame']['result']['contentItems'][0]['text'],'bounded')
        for change in (lambda v:v['params'].update(owned_handle='foreign'),
                       lambda v:v['params']['frame'].update(id='replacement'),
                       lambda v:v.update(method='BrokerMetadata'),
                       lambda v:v['params'].update(command='shell'),
                       lambda v:v['params']['frame']['result'].update(command='shell'),
                       lambda v:v['params']['frame']['result'].update(contentItems=[{'type':'inputImage','imageUrl':'synthetic'}]),
                       lambda v:v['params']['frame']['result']['contentItems'][0].update(text='x'*8193)):
            bad=copy.deepcopy(clean);change(bad)
            with self.assertRaises(Refused):validate_submission(bad,'synthetic-owned','native-request')

    def test_setup_requires_exact_desk_advertisement(self):
        channel=active();channel.stage='new'
        initialize={'id':1,'method':'initialize','params':{'clientInfo':{'name':'synthetic','title':'synthetic','version':'1'},'capabilities':{'experimentalApi':True}}}
        channel.metadata(initialize)
        channel.stage='subscription'
        frame={'id':2,'method':'thread/start','params':{'cwd':channel.workspace,'approvalPolicy':'never','sandbox':'read-only','ephemeral':False,'modelProvider':'openai','dynamicTools':[advertisement()]}}
        channel.metadata(frame)
        frame['params']['dynamicTools'][0]['name']='arbitrary-root-shell'
        with self.assertRaises(Refused):channel.metadata(frame)
